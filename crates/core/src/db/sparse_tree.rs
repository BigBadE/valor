//! Sparse property tree.
//!
//! A sparse tree stores CSS properties for only the DOM nodes that
//! participate in a given property group. Nodes with no relevant
//! properties take zero memory.
//!
//! Inheritance (for groups like Text) is resolved by walking the *DOM*
//! ancestors of a node and reading the nearest one that carries the
//! property in this tree. The tree itself stores no parent/child links —
//! the "sparse parent" of a node is simply its nearest in-tree DOM
//! ancestor, computed on demand. This makes the tree both
//! order-independent (insertion order never matters) and safe to write
//! from many threads at once: a node's membership and its properties are
//! the only state, and both live in concurrent maps.

use crate::{NodeId, Specificity};
use boxcar::Vec as BoxcarVec;
use dashmap::DashMap;
use lightningcss::properties::{Property, PropertyId};
use rustc_hash::FxBuildHasher;

/// Index into a `SparseTree`'s internal storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LocalId(pub u32);

/// A single property with its cascade specificity.
#[derive(Clone)]
pub struct SparseEntry {
    pub property: Property<'static>,
    pub specificity: Specificity,
}

/// A sparse tree for one property group.
///
/// Only DOM nodes that have at least one property in this group are
/// stored. Property storage is keyed by a dense `LocalId` allocated on
/// first insertion; `dom_to_local` maps DOM nodes to their slot.
///
/// Both maps are concurrent and insertion is order-independent, so
/// `set_property` may be called from many threads simultaneously and for
/// nodes in any order.
pub struct SparseTree {
    /// Per-node property storage, indexed by `LocalId`. Uses `FxBuildHasher`
    /// — `PropertyId` keys are hashed on every cascade/read and SipHash was a
    /// measured hot spot.
    props: BoxcarVec<DashMap<PropertyId<'static>, SparseEntry, FxBuildHasher>>,

    /// `NodeId` to `LocalId` mapping (only for nodes present in this tree).
    /// `FxBuildHasher` for the same reason — `NodeId` lookups dominate reads.
    dom_to_local: DashMap<NodeId, LocalId, FxBuildHasher>,
}

impl SparseTree {
    /// Create a new empty sparse tree.
    pub fn new() -> Self {
        Self {
            props: BoxcarVec::new(),
            dom_to_local: DashMap::with_hasher(FxBuildHasher),
        }
    }

    /// Check if a DOM node is present in this tree.
    pub fn contains(&self, node: NodeId) -> bool {
        self.dom_to_local.contains_key(&node)
    }

    /// Get the local ID for a DOM node, if present.
    pub fn local_id(&self, node: NodeId) -> Option<LocalId> {
        self.dom_to_local.get(&node).map(|ref_val| *ref_val)
    }

    /// Insert a DOM node into this sparse tree, returning its `LocalId`
    /// (existing if already present).
    ///
    /// Concurrency-safe and order-independent: the `dom_to_local` entry
    /// API guarantees the slot-allocating closure runs at most once per
    /// node, so there is exactly one `props.push` per node and the pushed
    /// index is the node's `LocalId`. Different nodes may be inserted from
    /// different threads in any order.
    fn ensure_node(&self, node: NodeId) -> LocalId {
        if let Some(existing) = self.dom_to_local.get(&node) {
            return *existing;
        }
        *self
            .dom_to_local
            .entry(node)
            .or_insert_with(|| LocalId(self.props.push(DashMap::with_hasher(FxBuildHasher)) as u32))
    }

    /// Set a property on a DOM node, inserting the node into the tree
    /// if it isn't already present.
    ///
    /// Returns `true` if the property value changed. Safe to call
    /// concurrently for distinct nodes (and for the same node — the
    /// per-node property map is itself concurrent).
    pub fn set_property(
        &self,
        node: NodeId,
        property: Property<'static>,
        specificity: Specificity,
    ) -> bool {
        let prop_id = property.property_id();
        let local = self.ensure_node(node);
        let node_props = &self.props[local.0 as usize];

        // Cascade: skip if existing entry has higher specificity.
        if let Some(existing) = node_props.get(&prop_id) {
            if specificity < existing.specificity {
                return false;
            }
            if existing.property == property {
                // Same value, just update specificity if needed.
                drop(existing);
                node_props.insert(
                    prop_id,
                    SparseEntry {
                        property,
                        specificity,
                    },
                );
                return false;
            }
        }

        node_props.insert(
            prop_id,
            SparseEntry {
                property,
                specificity,
            },
        );
        true
    }

    /// Get a property for a DOM node (no inheritance — just this node).
    pub fn get_local(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
    ) -> Option<Property<'static>> {
        let local = self.local_id(node)?;
        self.get_at_local(local, prop_id)
    }

    /// Get an inherited property for a DOM node by walking its DOM
    /// ancestors: check the node itself, then each ancestor, returning the
    /// nearest one that carries the property in this tree.
    ///
    /// This replaces stored sparse-tree parent links — the "sparse parent"
    /// of a node is its nearest in-tree DOM ancestor, so walking DOM
    /// ancestors and reading the first in-tree value is exactly equivalent,
    /// while being order-independent and concurrency-safe.
    ///
    /// `dom_ancestors` should yield successive parent `NodeId` values
    /// starting from the node's DOM parent.
    pub fn get_inherited_via_dom(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
        dom_ancestors: impl Iterator<Item = NodeId>,
    ) -> Option<Property<'static>> {
        if let Some(local) = self.local_id(node)
            && let Some(val) = self.get_at_local(local, prop_id)
        {
            return Some(val);
        }

        for ancestor in dom_ancestors {
            if let Some(local) = self.local_id(ancestor)
                && let Some(val) = self.get_at_local(local, prop_id)
            {
                return Some(val);
            }
        }
        None
    }

    /// Borrow a property at a local id and pass it to `f` without cloning it —
    /// the per-node map's read guard is held only for the duration of `f`.
    /// Returns `None` (without calling `f`) when the property is absent.
    pub fn with_at_local<R>(
        &self,
        local: LocalId,
        prop_id: &PropertyId<'static>,
        f: impl FnOnce(&Property<'static>) -> R,
    ) -> Option<R> {
        self.props[local.0 as usize]
            .get(prop_id)
            .map(|entry| f(&entry.property))
    }

    /// Borrow-based [`Self::get_local`]: pass the property to `f` instead of
    /// cloning it out. Returns `None` if the node is absent or lacks the
    /// property.
    pub fn with_local<R>(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
        f: impl FnOnce(&Property<'static>) -> R,
    ) -> Option<R> {
        let local = self.local_id(node)?;
        self.with_at_local(local, prop_id, f)
    }

    /// Resolve the [`LocalId`] that an inherited read of `prop_id` would land
    /// on: the node itself, else its nearest in-tree DOM ancestor carrying the
    /// property. Returns `None` if no node in the chain has it (caller falls
    /// back to the CSS initial value). Pairs with [`Self::with_at_local`] so the
    /// inherited read borrows rather than clones.
    pub fn inherited_local(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
        dom_ancestors: impl Iterator<Item = NodeId>,
    ) -> Option<LocalId> {
        if let Some(local) = self.local_id(node)
            && self.props[local.0 as usize].contains_key(prop_id)
        {
            return Some(local);
        }
        for ancestor in dom_ancestors {
            if let Some(local) = self.local_id(ancestor)
                && self.props[local.0 as usize].contains_key(prop_id)
            {
                return Some(local);
            }
        }
        None
    }

    /// Remove all properties for a DOM node and drop it from the tree.
    /// (The `LocalId` slot is abandoned — slots are never reused.)
    pub fn remove_node(&self, node: NodeId) {
        if let Some((_, local)) = self.dom_to_local.remove(&node) {
            self.props[local.0 as usize].clear();
        }
    }

    /// Remove a single property from a DOM node.
    ///
    /// Returns `true` if the property was present (and is now removed),
    /// `false` if the node is absent from this tree or did not carry the
    /// property. The node itself stays in the tree even if this was its
    /// last property; after removal, reads fall back to the sparse default
    /// (or, for inherited groups, an ancestor's value) because an absent
    /// entry is exactly equivalent to "default".
    pub fn remove_property(&self, node: NodeId, prop_id: &PropertyId<'static>) -> bool {
        let Some(local) = self.local_id(node) else {
            return false;
        };
        self.props[local.0 as usize].remove(prop_id).is_some()
    }

    /// Enumerate the `PropertyId`s currently set on a DOM node.
    ///
    /// Returns an empty `Vec` when the node is absent from this tree. The
    /// keys are collected eagerly so no per-node map lock is held by the
    /// caller while iterating.
    pub fn property_ids(&self, node: NodeId) -> Vec<PropertyId<'static>> {
        let Some(local) = self.local_id(node) else {
            return Vec::new();
        };
        self.props[local.0 as usize]
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Get a property at a specific local ID.
    fn get_at_local(
        &self,
        local: LocalId,
        prop_id: &PropertyId<'static>,
    ) -> Option<Property<'static>> {
        self.props[local.0 as usize]
            .get(prop_id)
            .map(|entry| entry.property.clone())
    }
}

impl Default for SparseTree {
    fn default() -> Self {
        Self::new()
    }
}
