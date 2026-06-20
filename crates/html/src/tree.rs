//! DOM tree structure using boxcar::Vec with atomic relationships.

use crate::types::{DomUpdate, NodeData};
use dashmap::{DashMap, DashSet};
use lasso::{Spur, ThreadedRodeo};
use rewrite_core::NodeId;
use rustc_hash::FxBuildHasher;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// Sentinel value indicating no node (used for parent of root).
const NO_NODE: u32 = u32::MAX;

/// Relationships for a single node.
pub struct NodeRelationships {
    pub parent: AtomicU32,
    pub first_child: AtomicU32,
    pub next_sibling: AtomicU32,
}

impl Default for NodeRelationships {
    fn default() -> Self {
        Self {
            parent: AtomicU32::new(NO_NODE),
            first_child: AtomicU32::new(NO_NODE),
            next_sibling: AtomicU32::new(NO_NODE),
        }
    }
}

/// DOM tree using boxcar::Vec for lock-free concurrent appends.
pub struct DomTree {
    pub nodes: boxcar::Vec<NodeData>,
    pub relationships: boxcar::Vec<NodeRelationships>,
    pub interner: Arc<ThreadedRodeo>,
    /// Post-parse attribute mutation overlay (simulates JS `setAttribute` /
    /// `classList.add`). Keyed by `(node, interned attribute name)`; a present
    /// entry shadows the parsed attribute value without mutating `NodeData`.
    attr_overrides: DashMap<(NodeId, Spur), Box<str>, FxBuildHasher>,
    /// Tombstone set for incrementally-removed nodes. `boxcar::Vec` is
    /// append-only and cannot truly delete a slot, so removal is modeled as a
    /// tombstone: a removed node is filtered out of the *canonical* children
    /// iteration ([`DomTree::children`]) — and therefore out of sibling
    /// navigation, layout, and selector matching, all of which route through it
    /// — so it disappears from its parent's child list everywhere at once.
    /// Simulates JS `node.remove()` / `parent.removeChild(child)`.
    removed: DashSet<NodeId, FxBuildHasher>,
    /// Reparent overlay for incrementally-moved nodes (`node → new parent`).
    /// `boxcar::Vec` relationships are append-only, so a move is modeled as an
    /// override analogous to `removed`/`attr_overrides`: a present entry shadows
    /// the node's original parent without mutating `relationships`. The two
    /// chokepoints honor it so the move is consistent for layout AND selector
    /// matching: [`DomTree::parent`] returns the override, and
    /// [`DomTree::children`] drops nodes reparented *away* (via the original
    /// linked-list walk) and appends nodes reparented *in* (after the original
    /// children — append order; exact sibling order among moved-in nodes is not
    /// preserved). Simulates JS `newParent.appendChild(node)` reparenting.
    reparent: DashMap<NodeId, NodeId, FxBuildHasher>,
    /// Fast-path flags: true once any node has been removed / reparented. The
    /// overwhelmingly common case is no structural mutation, where `children`,
    /// `parent`, and sibling navigation must NOT pay for a `removed`/`reparent`
    /// DashMap probe (or a `reparented_in` scan + `Vec` alloc) on the hot tree-
    /// traversal path. These let those paths stay a pure linked-list walk until
    /// a mutation actually happens.
    has_removed: std::sync::atomic::AtomicBool,
    has_reparented: std::sync::atomic::AtomicBool,
    /// Dynamic interaction state per node, as a bitmask of [`HOVER`]/[`ACTIVE`]/
    /// [`FOCUS`]. Drives the dynamic pseudo-classes (`:hover`, `:active`,
    /// `:focus`) in selector matching. Absent entry == no state set.
    dynamic_state: DashMap<NodeId, u8, FxBuildHasher>,
    /// Fast-path flag: true once any dynamic state has been set, so the matcher's
    /// `:hover`/`:active`/`:focus` checks stay free until interaction begins.
    has_dynamic_state: std::sync::atomic::AtomicBool,
}

/// Dynamic-state bit: pointer is over the node (`:hover`).
pub const HOVER: u8 = 1 << 0;
/// Dynamic-state bit: node is being activated, e.g. mouse-down (`:active`).
pub const ACTIVE: u8 = 1 << 1;
/// Dynamic-state bit: node has focus (`:focus`).
pub const FOCUS: u8 = 1 << 2;

impl DomTree {
    pub fn new(interner: Arc<ThreadedRodeo>) -> Self {
        Self {
            nodes: boxcar::Vec::new(),
            relationships: boxcar::Vec::new(),
            interner,
            attr_overrides: DashMap::with_hasher(FxBuildHasher),
            removed: DashSet::with_hasher(FxBuildHasher),
            reparent: DashMap::with_hasher(FxBuildHasher),
            has_removed: std::sync::atomic::AtomicBool::new(false),
            has_reparented: std::sync::atomic::AtomicBool::new(false),
            dynamic_state: DashMap::with_hasher(FxBuildHasher),
            has_dynamic_state: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Whether `node` currently has all of the given dynamic-state `bits` set.
    /// Returns `false` instantly (no map probe) until any state has been set.
    #[inline]
    pub fn has_dynamic_state(&self, node: NodeId, bits: u8) -> bool {
        if !self.has_dynamic_state.load(Ordering::Relaxed) {
            return false;
        }
        self.dynamic_state
            .get(&node)
            .is_some_and(|state| *state & bits == bits)
    }

    /// Set or clear dynamic-state `bits` on `node`. Returns `true` if the node's
    /// state actually changed (so callers can skip a redundant restyle).
    pub fn set_dynamic_state(&self, node: NodeId, bits: u8, on: bool) -> bool {
        if on {
            self.has_dynamic_state.store(true, Ordering::Relaxed);
        }
        let mut entry = self.dynamic_state.entry(node).or_insert(0);
        let previous = *entry;
        if on {
            *entry |= bits;
        } else {
            *entry &= !bits;
        }
        *entry != previous
    }

    /// Whether any structural mutation (removal or reparent) has occurred — the
    /// child-listing / sibling / parent paths use this to skip overlay probes.
    #[inline]
    fn structurally_mutated(&self) -> bool {
        self.has_removed.load(Ordering::Relaxed) || self.has_reparented.load(Ordering::Relaxed)
    }

    /// Tombstone a node, removing it from its parent's child list everywhere
    /// (layout, sibling navigation, selector matching). Simulates JS
    /// `node.remove()`. The slot in `nodes`/`relationships` is left in place
    /// (boxcar is append-only); the node simply stops appearing in any
    /// canonical children iteration.
    pub fn remove_node(&self, node: NodeId) {
        self.removed.insert(node);
        self.has_removed.store(true, Ordering::Relaxed);
    }

    /// Whether `node` has been tombstoned by [`DomTree::remove_node`].
    pub fn is_removed(&self, node: NodeId) -> bool {
        self.removed.contains(&node)
    }

    /// Reparent `node` under `new_parent`, moving it from its old parent's child
    /// list to `new_parent`'s — the structural-axis counterpart to
    /// [`DomTree::remove_node`]. Simulates JS `newParent.appendChild(node)`.
    /// The slots in `nodes`/`relationships` are untouched (boxcar is
    /// append-only); the move is recorded as an override consulted by the same
    /// chokepoints the tombstone filters: [`DomTree::parent`] returns
    /// `new_parent`, and [`DomTree::children`] drops `node` from its old parent's
    /// walk while appending it to `new_parent`'s (after the original children).
    pub fn move_node(&self, node: NodeId, new_parent: NodeId) {
        self.reparent.insert(node, new_parent);
        self.has_reparented.store(true, Ordering::Relaxed);
    }

    /// The effective parent of `node`, honoring the reparent overlay: the
    /// override if [`DomTree::move_node`] moved `node`, else its original parent.
    pub fn effective_parent(&self, node: NodeId) -> Option<NodeId> {
        if self.has_reparented.load(Ordering::Relaxed)
            && let Some(p) = self.reparent.get(&node)
        {
            return Some(*p);
        }
        self.original_parent(node)
    }

    /// Nodes reparented *into* `parent` by [`DomTree::move_node`] (excluding
    /// removed ones), in append order. Empty for most parents.
    fn reparented_in(&self, parent: NodeId) -> Vec<NodeId> {
        // No move has happened: skip the whole-map scan + allocation entirely.
        if !self.has_reparented.load(Ordering::Relaxed) {
            return Vec::new();
        }
        self.reparent
            .iter()
            .filter(|e| *e.value() == parent && !self.is_removed(*e.key()))
            .map(|e| *e.key())
            .collect()
    }

    /// Set (or override) an attribute on a node post-parse, simulating
    /// JS `element.setAttribute(key, value)`. The override layer is consulted
    /// by [`DomTree::node_attribute`] and never mutates `NodeData`.
    pub fn set_attribute(&self, node: NodeId, key: &str, value: &str) {
        let key = self.interner.get_or_intern(key);
        self.attr_overrides.insert((node, key), value.into());
    }

    /// Replace the full class list on a node, simulating
    /// `element.className = class_list` / `classList` mutations.
    pub fn set_class(&self, node: NodeId, class_list: &str) {
        self.set_attribute(node, "class", class_list);
    }

    /// All attribute names currently present on `node` (current, non-empty
    /// values), merging post-parse overrides (JS `setAttribute`/`className` —
    /// the only source for JS-created elements, whose parsed attribute map is
    /// empty) with the parsed attributes. Overrides cleared to "" (i.e.
    /// `removeAttribute`) are excluded.
    pub fn attribute_names(&self, node: NodeId) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for entry in self.attr_overrides.iter() {
            if entry.key().0 == node && !entry.value().is_empty() {
                let name = self.interner.resolve(&entry.key().1).to_owned();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        if let Some(NodeData::Element { attributes, .. }) = self.get_node(node) {
            for key in attributes.keys() {
                let name = self.interner.resolve(key).to_owned();
                if !names.contains(&name)
                    && self
                        .node_attribute(node, &name)
                        .is_some_and(|value| !value.is_empty())
                {
                    names.push(name);
                }
            }
        }
        names
    }

    /// Read an attribute for a node, consulting the post-parse override layer
    /// first and falling back to the parsed `NodeData::Element` attributes.
    /// Returns `None` for non-element nodes or absent attributes.
    pub fn node_attribute(&self, node: NodeId, key: &str) -> Option<Box<str>> {
        let key = self.interner.get(key)?;
        if let Some(value) = self.attr_overrides.get(&(node, key)) {
            return Some(value.clone());
        }
        let NodeData::Element { attributes, .. } = self.get_node(node)? else {
            return None;
        };
        attributes.get(&key).cloned()
    }

    /// Borrow a node's attribute value without allocating: invoke `f` with the
    /// value as `&str`, returning `None` if the attribute is absent.
    ///
    /// This is the allocation-free twin of [`Self::node_attribute`] (which clones
    /// the value into a `Box<str>`). The selector matcher calls this on the order
    /// of millions of times per styling pass — once per class/id/attribute
    /// component per candidate rule per node — so the per-call heap clone
    /// dominated CSS matching cost on real pages. Borrowing instead removes it.
    pub fn with_node_attribute<R>(
        &self,
        node: NodeId,
        key: &str,
        f: impl FnOnce(&str) -> R,
    ) -> Option<R> {
        let key = self.interner.get(key)?;
        if let Some(value) = self.attr_overrides.get(&(node, key)) {
            return Some(f(&value));
        }
        let NodeData::Element { attributes, .. } = self.get_node(node)? else {
            return None;
        };
        attributes.get(&key).map(|value| f(value))
    }

    /// Whether `node` has attribute `key` set (allocation-free).
    pub fn has_node_attribute(&self, node: NodeId, key: &str) -> bool {
        self.with_node_attribute(node, key, |_| ()).is_some()
    }

    pub fn apply_update(&self, update: DomUpdate) -> NodeId {
        match update {
            DomUpdate::CreateNode(data) => {
                let idx = self.nodes.push(data);
                self.relationships.push(Default::default());
                NodeId(idx as u32)
            }
            DomUpdate::AppendChild { parent, child } => {
                let child_rel = &self.relationships[child.0 as usize];
                child_rel.parent.store(parent.0, Ordering::Release);

                let parent_rel = &self.relationships[parent.0 as usize];
                let old_first = parent_rel.first_child.swap(child.0, Ordering::AcqRel);
                if old_first != NO_NODE {
                    child_rel.next_sibling.store(old_first, Ordering::Release);
                }
                child
            }
        }
    }

    /// Physically unlink `node` from its current parent's sibling chain,
    /// splicing it out of the singly-linked child list and returning its old
    /// parent (if any). The relationship slot stays in `relationships` (boxcar
    /// is append-only); only the atomic pointers are rewritten. This is the
    /// shared primitive behind the ordered structural mutations
    /// ([`DomTree::insert_before`]/[`DomTree::remove_child`]) — unlike the
    /// tombstone/reparent overlays it mutates the real list, so it must only run
    /// once parsing is complete and the tree is no longer concurrently appended.
    pub fn unlink(&self, node: NodeId) -> Option<NodeId> {
        let parent = self.original_parent(node)?;
        let node_next = self.relationships[node.0 as usize]
            .next_sibling
            .load(Ordering::Acquire);
        let parent_rel = &self.relationships[parent.0 as usize];
        if parent_rel.first_child.load(Ordering::Acquire) == node.0 {
            // `node` heads the list (it is the DOM-last child): the new head is
            // whatever it pointed at (its DOM-previous sibling).
            parent_rel.first_child.store(node_next, Ordering::Release);
        } else {
            // Otherwise find the predecessor whose `next` points at `node` and
            // splice `node` out of the chain. Bounded against a malformed chain.
            let mut cursor = parent_rel.first_child.load(Ordering::Acquire);
            let mut guard = self.nodes.count() + 1;
            while cursor != NO_NODE && guard != 0 {
                guard -= 1;
                let cursor_rel = &self.relationships[cursor as usize];
                let next = cursor_rel.next_sibling.load(Ordering::Acquire);
                if next == node.0 {
                    cursor_rel.next_sibling.store(node_next, Ordering::Release);
                    break;
                }
                cursor = next;
            }
        }
        let node_rel = &self.relationships[node.0 as usize];
        node_rel.next_sibling.store(NO_NODE, Ordering::Release);
        node_rel.parent.store(NO_NODE, Ordering::Release);
        Some(parent)
    }

    /// Insert `child` immediately before `reference` in `parent`'s child list
    /// (DOM order); `reference == None` appends as the DOM-last child. `child`
    /// is first unlinked from any current parent (so this doubles as a move) and
    /// un-tombstoned. Returns `child`'s previous parent, if it had one.
    ///
    /// The splice exploits the prepend-to-head storage: `next_sibling` points to
    /// the DOM-*previous* sibling, so placing `child` DOM-before `reference` is
    /// simply `child.next = reference.next; reference.next = child` — an O(1)
    /// singly-linked-list insertion that needs no list reversal.
    pub fn insert_before(
        &self,
        parent: NodeId,
        child: NodeId,
        reference: Option<NodeId>,
    ) -> Option<NodeId> {
        // Reject a hierarchy cycle (DOM `HierarchyRequestError`): a node may not
        // be inserted into itself or its own descendant, which would make it its
        // own ancestor and send every parent-chain walk (is-connected, ancestors,
        // selector matching) into an unkillable native infinite loop. V8's
        // execution-termination watchdog can interrupt JS but NOT native Rust, so
        // this must be prevented at the source.
        if parent == child || self.is_ancestor(child, parent) {
            return None;
        }
        let old_parent = self.unlink(child);
        self.removed.remove(&child);
        match reference {
            None => {
                self.apply_update(DomUpdate::AppendChild { parent, child });
            }
            Some(reference) => {
                let child_rel = &self.relationships[child.0 as usize];
                child_rel.parent.store(parent.0, Ordering::Release);
                let ref_next = self.relationships[reference.0 as usize]
                    .next_sibling
                    .swap(child.0, Ordering::AcqRel);
                self.relationships[child.0 as usize]
                    .next_sibling
                    .store(ref_next, Ordering::Release);
            }
        }
        old_parent
    }

    /// Whether `ancestor` is `node` or one of its ancestors, walking the parent
    /// chain. Bounded by the node count so a pre-existing cycle can't spin.
    pub fn is_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut cursor = Some(node);
        let mut guard = self.nodes.count() + 1;
        while let Some(current) = cursor {
            if current == ancestor {
                return true;
            }
            if guard == 0 {
                break;
            }
            guard -= 1;
            cursor = self.parent(current);
        }
        false
    }

    /// Remove `child` from `parent` (DOM `removeChild`), physically unlinking it.
    /// No-op (returns `false`) if `child` is not currently a child of `parent`.
    pub fn remove_child(&self, parent: NodeId, child: NodeId) -> bool {
        if self.parent(child) != Some(parent) {
            return false;
        }
        self.unlink(child);
        true
    }

    /// Get the parent of a node, if it has one. Honors the reparent overlay
    /// (the single parent-lookup chokepoint), so a moved node reports its new
    /// parent everywhere at once — layout, sibling navigation, selector matching.
    pub fn parent(&self, node: NodeId) -> Option<NodeId> {
        if self.has_reparented.load(Ordering::Relaxed)
            && let Some(p) = self.reparent.get(&node)
        {
            return Some(*p);
        }
        self.original_parent(node)
    }

    /// The raw parent stored in `relationships`, ignoring the reparent overlay.
    /// Used by [`DomTree::children`] to walk a parent's *original* child list
    /// (the overlay is applied on top: away-moved children are filtered, in-moved
    /// children appended).
    fn original_parent(&self, node: NodeId) -> Option<NodeId> {
        let parent_id = self.relationships[node.0 as usize]
            .parent
            .load(Ordering::Acquire);
        if parent_id == NO_NODE || parent_id == node.0 {
            None
        } else {
            Some(NodeId(parent_id))
        }
    }

    /// Get the first child of a node, if it has one.
    pub fn first_child(&self, node: NodeId) -> Option<NodeId> {
        let fc = self.relationships[node.0 as usize]
            .first_child
            .load(Ordering::Acquire);
        if fc == NO_NODE {
            None
        } else {
            Some(NodeId(fc))
        }
    }

    /// Get the next sibling of a node, if it has one.
    pub fn next_sibling(&self, node: NodeId) -> Option<NodeId> {
        let ns = self.relationships[node.0 as usize]
            .next_sibling
            .load(Ordering::Acquire);
        if ns == NO_NODE {
            None
        } else {
            Some(NodeId(ns))
        }
    }

    /// The nearest DOM-previous *element* sibling, in O(1) amortized time.
    ///
    /// The child list is stored prepend-to-head, so the raw `next_sibling`
    /// pointer points toward DOM-*earlier* siblings — walking it to the first
    /// element yields the same node as `prev_siblings().find(element)` but
    /// without scanning the whole child list (the latter is O(n), making
    /// per-child callers O(n²)). Falls back to that scan when the
    /// reparent/remove overlay is active, since the raw pointers bypass it.
    pub fn prev_element_sibling(&self, node: NodeId) -> Option<NodeId> {
        if self.structurally_mutated() {
            return self
                .prev_siblings(node)
                .find(|&id| matches!(self.get_node(id), Some(NodeData::Element { .. })));
        }
        let mut current = self.next_sibling(node);
        while let Some(id) = current {
            if matches!(self.get_node(id), Some(NodeData::Element { .. })) {
                return Some(id);
            }
            current = self.next_sibling(id);
        }
        None
    }

    /// Whether `node` is the DOM-*last* element child of its parent, in O(1)
    /// amortized time. Equivalent to "has no following element sibling".
    ///
    /// Prepend-to-head storage means `first_child` is the DOM-last child, so the
    /// last *element* child is the first element reached walking `next_sibling`
    /// from `first_child`. Falls back to a forward scan when the
    /// reparent/remove overlay is active (the raw pointers bypass it).
    pub fn is_last_element_child(&self, node: NodeId) -> bool {
        let Some(parent) = self.parent(node) else {
            return true;
        };
        if self.structurally_mutated() {
            return !self
                .next_siblings(node)
                .any(|id| matches!(self.get_node(id), Some(NodeData::Element { .. })));
        }
        let mut current = self.first_child(parent);
        while let Some(id) = current {
            if matches!(self.get_node(id), Some(NodeData::Element { .. })) {
                return id == node;
            }
            current = self.next_sibling(id);
        }
        false
    }

    /// Iterate over all children of a node.
    ///
    /// The reparent overlay is applied here (the child-listing chokepoint):
    /// nodes moved *away* from `node` are skipped during the linked-list walk,
    /// and nodes moved *in* to `node` are yielded **first**, before the original
    /// children. `children()` yields *reverse* DOM order (last-appended first,
    /// from the prepend-to-head linked list), and a reparented-in node is
    /// logically the newest child (DOM-last), so it leads the iterator — placing
    /// it last in DOM order, after the original children. This keeps sibling
    /// navigation (`prev_siblings`/`next_siblings`, which key off this ordering)
    /// and block flow consistent: a moved-in node flows after the existing ones.
    /// Exact sibling order *among* multiple moved-in nodes is append order and
    /// not otherwise specified. Tombstoned (removed) nodes are filtered as before.
    pub fn children(&self, node: NodeId) -> ChildrenIter<'_> {
        ChildrenIter {
            tree: self,
            current: self.first_child(node),
            // Snapshot the reparented-in set so iteration is stable. Empty (no
            // allocation churn) for the overwhelmingly common no-move case.
            reparented_in: self.reparented_in(node),
            in_index: 0,
            // Snapshot once: when no structural mutation has occurred, `next`
            // skips the per-node removed/reparent DashMap probes and is a pure
            // linked-list walk.
            filtered: self.structurally_mutated(),
            // Safety bound: a malformed sibling chain (e.g. a cycle introduced by
            // an out-of-spec JS `insertBefore`) must never spin forever in native
            // code and hang the whole engine. No valid child list can exceed the
            // node count, so stop there.
            guard: self.nodes.count() + 1,
        }
    }

    /// The immediate DOM-*next* sibling of `node` (any node type), or `None`.
    ///
    /// Prepend-to-head storage makes raw `next_sibling` point DOM-*backward*, so
    /// the DOM-next sibling is the node whose raw `next` is `node` — found by an
    /// allocation-free walk of the parent's raw chain. Falls back to the
    /// overlay-aware [`DomTree::next_siblings`] when a remove/reparent overlay is
    /// active (the raw pointers bypass it). O(siblings), no allocation on the
    /// splice path — important because frameworks walk siblings per child.
    pub fn next_sibling_dom(&self, node: NodeId) -> Option<NodeId> {
        if self.structurally_mutated() {
            return self.next_siblings(node).next();
        }
        let parent = self.parent(node)?;
        let mut current = self.first_child(parent);
        let mut guard = self.nodes.count() + 1;
        while let Some(candidate) = current {
            if self.next_sibling(candidate) == Some(node) {
                return Some(candidate);
            }
            if guard == 0 {
                break;
            }
            guard -= 1;
            current = self.next_sibling(candidate);
        }
        None
    }

    /// The immediate DOM-*previous* sibling of `node` (any node type), or `None`.
    /// O(1): raw `next_sibling` already points at the DOM-previous sibling.
    pub fn prev_sibling_dom(&self, node: NodeId) -> Option<NodeId> {
        if self.structurally_mutated() {
            return self.prev_siblings(node).next();
        }
        self.next_sibling(node)
    }

    /// The nearest DOM-*next* *element* sibling of `node`, or `None`. Allocation-
    /// free raw walk on the splice path; overlay-aware fallback otherwise.
    pub fn next_element_sibling(&self, node: NodeId) -> Option<NodeId> {
        if self.structurally_mutated() {
            return self
                .next_siblings(node)
                .find(|&id| matches!(self.get_node(id), Some(NodeData::Element { .. })));
        }
        let mut current = self.next_sibling_dom(node);
        while let Some(id) = current {
            if matches!(self.get_node(id), Some(NodeData::Element { .. })) {
                return Some(id);
            }
            current = self.next_sibling_dom(id);
        }
        None
    }

    /// Get the index of a node among its siblings (0-based, DOM order).
    pub fn sibling_index(&self, node: NodeId) -> usize {
        let Some(parent) = self.parent(node) else {
            return 0;
        };
        // children() is in reverse DOM order, so count how many
        // siblings come AFTER this node in the iterator (= before in DOM).
        let all: Vec<NodeId> = self.children(parent).collect();
        let rev_pos = all.iter().position(|&n| n == node).unwrap_or(0);
        all.len().saturating_sub(1) - rev_pos
    }

    /// Iterate over previous siblings of a node in DOM order (closest first).
    ///
    /// Note: `children()` iterates in reverse insertion order (last-appended
    /// first), so DOM-previous siblings are those that appear AFTER `node`
    /// in the `children()` iterator.
    pub fn prev_siblings(&self, node: NodeId) -> PrevSiblingsIter {
        let Some(parent) = self.parent(node) else {
            return PrevSiblingsIter {
                siblings: Vec::new(),
                index: 0,
            };
        };
        // children() yields reverse DOM order. Skip until we find `node`,
        // then everything after it in the iterator is a DOM-previous sibling.
        let siblings: Vec<NodeId> = self
            .children(parent)
            .skip_while(|&n| n != node)
            .skip(1) // skip `node` itself
            .collect();
        let index = siblings.len();
        PrevSiblingsIter { siblings, index }
    }

    /// Get the node data for a node by ID.
    pub fn get_node(&self, node: NodeId) -> Option<&NodeData> {
        let idx = node.0 as usize;
        if idx < self.nodes.count() {
            Some(&self.nodes[idx])
        } else {
            None
        }
    }

    /// Get the text content of a node, if it is a text node.
    pub fn text_content(&self, node: NodeId) -> Option<&str> {
        match self.get_node(node)? {
            NodeData::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Iterate over next siblings of a node in DOM order.
    ///
    /// Note: `children()` iterates in reverse insertion order, so
    /// DOM-next siblings are those that appear BEFORE `node` in
    /// the `children()` iterator (collected and reversed).
    pub fn next_siblings(&self, node: NodeId) -> NextSiblingsIter {
        let Some(parent) = self.parent(node) else {
            return NextSiblingsIter {
                siblings: Vec::new(),
                index: 0,
            };
        };
        // children() yields reverse DOM order. Nodes before `node`
        // in the iterator are DOM-later siblings.
        let mut siblings: Vec<NodeId> = self.children(parent).take_while(|&n| n != node).collect();
        siblings.reverse(); // reverse so closest-next comes first
        let index = 0;
        NextSiblingsIter { siblings, index }
    }
}

/// Iterator over children of a node.
pub struct ChildrenIter<'a> {
    tree: &'a DomTree,
    current: Option<NodeId>,
    /// Nodes reparented *into* this parent, yielded after the original list.
    reparented_in: Vec<NodeId>,
    /// Cursor into `reparented_in` once the original walk is exhausted.
    in_index: usize,
    /// Whether any removal/reparent has occurred (snapshot). When false, `next`
    /// skips the overlay probes — a pure linked-list walk.
    filtered: bool,
    /// Remaining iteration budget — a backstop against a malformed (cyclic)
    /// sibling chain. Decremented per yielded/skipped node; at 0 the iterator
    /// ends rather than spinning forever.
    guard: usize,
}

impl Iterator for ChildrenIter<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.guard == 0 {
            return None;
        }
        self.guard -= 1;
        // Reparented-in nodes lead (they are the newest children — DOM-last —
        // and `children()` yields reverse-DOM order, last-appended first).
        if self.in_index < self.reparented_in.len() {
            let node = self.reparented_in[self.in_index];
            self.in_index += 1;
            return Some(node);
        }
        // Fast path: no structural mutation has ever happened, so no node is
        // removed or reparented — walk the original linked list with zero
        // overlay probes (the common case for every page that doesn't mutate).
        if !self.filtered {
            let node = self.current?;
            self.current = self.tree.next_sibling(node);
            return Some(node);
        }
        // Canonical children walk + the tombstone/reparent chokepoint: skip any
        // removed node OR any node reparented *away* from this parent, so it
        // vanishes from this parent's child list for every consumer (layout,
        // sibling navigation built on `children`, the selector matcher). A
        // filtered first child or a filtered run of middle siblings is
        // transparently stepped over.
        loop {
            let node = self.current?;
            self.current = self.tree.next_sibling(node);
            // `reparent` holding `node` means it was moved away from the parent
            // whose original list we're walking — skip it (it now appears under
            // its new parent's reparented-in lead instead).
            if !self.tree.is_removed(node) && !self.tree.reparent.contains_key(&node) {
                return Some(node);
            }
            // A skipped node still consumes the cycle-backstop budget so a chain
            // of all-skipped nodes can't spin forever.
            if self.guard == 0 {
                return None;
            }
            self.guard -= 1;
        }
    }
}

/// Iterator over previous siblings (closest first).
pub struct PrevSiblingsIter {
    siblings: Vec<NodeId>,
    index: usize,
}

impl Iterator for PrevSiblingsIter {
    type Item = NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index == 0 {
            return None;
        }
        self.index -= 1;
        Some(self.siblings[self.index])
    }
}

/// Iterator over next siblings.
pub struct NextSiblingsIter {
    siblings: Vec<NodeId>,
    index: usize,
}

impl Iterator for NextSiblingsIter {
    type Item = NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.siblings.len() {
            return None;
        }
        let node = self.siblings[self.index];
        self.index += 1;
        Some(node)
    }
}

impl rewrite_core::TreeAccess for DomTree {
    fn parent(&self, node: NodeId) -> Option<NodeId> {
        self.parent(node)
    }

    fn children(&self, node: NodeId) -> Vec<NodeId> {
        self.children(node).collect()
    }
}
