//! Database for CSS property storage.
//!
//! Properties are stored in sparse trees grouped by domain (text,
//! background, box model, layout mode, position). Only DOM nodes
//! that have at least one property in a group appear in that group's
//! tree, so unused nodes take zero memory.

use crate::db::property_group::{PropertyGroup, classify};
use crate::db::sparse_tree::SparseTree;
use crate::db::tree_access::TreeAccess;
use crate::{NodeId, Specificity};
use dashmap::DashMap;
use lightningcss::properties::border::LineStyle;
use lightningcss::properties::{Property, PropertyId};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Central database for CSS property storage.
///
/// Five sparse trees hold properties by domain group. The database
/// owns a reference to the DOM tree for ancestor lookups during
/// insertion and inherited-property queries.
pub struct Database {
    /// Text properties (font, color, text-align, …). Inherited.
    pub text: SparseTree,
    /// Background / visual properties (background-color, border-color, opacity, …).
    pub background: SparseTree,
    /// Box-model properties (width, height, margin, padding, border-width, …).
    pub box_model: SparseTree,
    /// Layout-mode properties (display, flex-*, grid-*, gap, …).
    pub layout: SparseTree,
    /// Positioning properties (position, top/right/bottom/left, z-index).
    pub position: SparseTree,
    /// DOM tree access for parent lookups.
    tree: Arc<dyn TreeAccess>,
    /// Set the first time any `float` declaration is stored on THIS document.
    /// Lets the layout float-intrusion pass skip its work on float-free pages
    /// (one relaxed load). Per-database so one page's floats never slow another.
    has_floats: AtomicBool,
    /// Set the first time any multi-column declaration (`column-count` /
    /// `column-width` / `columns`) is stored on THIS document. Lets the layout
    /// multicol routing skip its per-node container probe on the (overwhelmingly
    /// common) multicol-free page. Per-database, like [`Self::has_floats`].
    has_columns: AtomicBool,
    /// Animated computed-value overrides (CSS transitions / animations).
    ///
    /// While a transition or animation is running on a `(node, property)`, the
    /// animator writes the *interpolated* value here each clock tick; reads via
    /// [`Self::get_property`] see the override instead of the cascade value (the
    /// cascade keeps the underlying target, readable via
    /// [`Self::get_property_base`]). Both layout (through the styler context)
    /// and paint read `get_property`, so an override drives every consumer.
    /// Small per node (only the animated properties), so a linear scan matches.
    animation_overrides: DashMap<NodeId, Vec<Property<'static>>>,
    /// Fast gate for [`Self::get_property`]: set the first time any override is
    /// stored, so animation-free pages (the overwhelmingly common case) pay one
    /// relaxed load per read and never touch the override map.
    has_overrides: AtomicBool,
}

impl Database {
    /// Create a new database backed by the given DOM tree.
    pub fn new(tree: Arc<dyn TreeAccess>) -> Self {
        Self {
            text: SparseTree::new(),
            background: SparseTree::new(),
            box_model: SparseTree::new(),
            layout: SparseTree::new(),
            position: SparseTree::new(),
            tree,
            has_floats: AtomicBool::new(false),
            has_columns: AtomicBool::new(false),
            animation_overrides: DashMap::new(),
            has_overrides: AtomicBool::new(false),
        }
    }

    /// The current animated override for `(node, prop_id)`, if any.
    fn override_for(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
    ) -> Option<Property<'static>> {
        let entry = self.animation_overrides.get(&node)?;
        entry
            .iter()
            .find(|prop| prop.property_id() == *prop_id)
            .cloned()
    }

    /// Store (or update) an animated computed-value override for `node`.
    /// Returns `true` when the stored value actually changed — the caller uses
    /// this to notify/invalidate only values that moved this tick.
    pub fn set_override(&self, node: NodeId, property: Property<'static>) -> bool {
        self.has_overrides.store(true, Ordering::Relaxed);
        let mut entry = self.animation_overrides.entry(node).or_default();
        let prop_id = property.property_id();
        if let Some(slot) = entry.iter_mut().find(|prop| prop.property_id() == prop_id) {
            if *slot == property {
                false
            } else {
                *slot = property;
                true
            }
        } else {
            entry.push(property);
            true
        }
    }

    /// Remove the animated override for `(node, prop_id)`, so reads fall back to
    /// the cascade (base) value. Returns `true` when an override was present.
    pub fn remove_override(&self, node: NodeId, prop_id: &PropertyId<'static>) -> bool {
        let Some(mut entry) = self.animation_overrides.get_mut(&node) else {
            return false;
        };
        let before = entry.len();
        entry.retain(|prop| prop.property_id() != *prop_id);
        before != entry.len()
    }

    /// Whether any `float` declaration has been stored on this document.
    pub fn has_floats(&self) -> bool {
        self.has_floats.load(Ordering::Relaxed)
    }

    /// Whether any multi-column declaration has been stored on this document.
    pub fn has_columns(&self) -> bool {
        self.has_columns.load(Ordering::Relaxed)
    }

    /// Get the sparse tree for a property group.
    pub fn tree_for_group(&self, group: PropertyGroup) -> &SparseTree {
        match group {
            PropertyGroup::Text => &self.text,
            PropertyGroup::Background => &self.background,
            PropertyGroup::BoxModel => &self.box_model,
            PropertyGroup::Layout => &self.layout,
            PropertyGroup::Position => &self.position,
        }
    }

    /// Whether `node` has *any* explicitly-set property in `prop_id`'s group.
    /// When false, every property in that group has its default value on this
    /// node — the sparse-tree "this node is boring" oracle. O(1).
    pub fn group_present(&self, node: NodeId, prop_id: &PropertyId<'static>) -> bool {
        classify(prop_id).is_some_and(|group| self.tree_for_group(group).contains(node))
    }

    /// Set a property for a node, routing it to the appropriate sparse
    /// tree based on its property group.
    ///
    /// Automatically finds the sparse-tree parent by walking DOM
    /// ancestors when a node is first inserted into a tree.
    ///
    /// Returns `true` if the property value changed.
    pub fn set_property(
        &self,
        node: NodeId,
        property: Property<'static>,
        specificity: Specificity,
    ) -> bool {
        let prop_id = property.property_id();

        // Flip the global float flag the first time any `float` declaration is
        // stored, so the layout float-intrusion pass can skip its document walk
        // entirely on the (overwhelmingly common) float-free page.
        if let Property::Custom(custom) = &property
            && custom.name.as_ref() == "float"
        {
            self.has_floats.store(true, Ordering::Relaxed);
        }

        // Likewise flip the multicol flag the first time a `column-count` /
        // `column-width` / `columns` declaration is stored (the multicol-defining
        // properties; `column-gap` alone is shared with flex/grid and does NOT
        // make a multicol container).
        if let Property::Custom(custom) = &property
            && matches!(
                custom.name.as_ref(),
                "column-count" | "column-width" | "columns"
            )
        {
            self.has_columns.store(true, Ordering::Relaxed);
        }

        let Some(group) = classify(&prop_id) else {
            return false;
        };

        // Order-independent and concurrency-safe: the sparse tree stores no
        // relationship links (inheritance walks DOM ancestors on read), so a
        // node can be inserted in any order, from any thread.
        self.tree_for_group(group)
            .set_property(node, property, specificity)
    }

    /// Get a property for a node by `PropertyId`.
    ///
    /// For inherited groups (Text), walks up DOM ancestors via the
    /// sparse tree until a value is found. If no ancestor has the
    /// property, returns the CSS initial value for well-known
    /// inherited properties. For non-inherited groups, returns only
    /// the value explicitly set on this node.
    ///
    /// Applies computed-value dependencies: `border-*-width` returns
    /// `None` when the corresponding `border-*-style` is absent or `none`.
    pub fn get_property(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
    ) -> Option<Property<'static>> {
        // A running transition/animation overrides the cascade value with the
        // current interpolated one. One relaxed load on animation-free pages.
        if self.has_overrides.load(Ordering::Relaxed)
            && let Some(over) = self.override_for(node, prop_id)
        {
            return Some(over);
        }
        self.get_property_base(node, prop_id)
    }

    /// As [`Self::get_property`] but IGNORING animated overrides: the underlying
    /// cascade value. The animator interpolates *toward* this (the transition
    /// target / the animation's underlying value), so it must not read its own
    /// override back.
    pub fn get_property_base(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
    ) -> Option<Property<'static>> {
        // CSS spec: border-width computes to 0 when border-style is none.
        // The border-width value therefore depends on the border-style; record
        // that read so a border-style change invalidates the width read (the
        // gating happens here, bypassing the styler's `get_property`).
        if is_border_width_prop(prop_id) {
            crate::record_css_read(node, &border_style_for_width(prop_id));
            if !self.has_border_style(node, prop_id) {
                return None;
            }
        }

        let group = classify(prop_id)?;
        let tree = self.tree_for_group(group);

        if group.is_inherited() {
            let dom_tree = &self.tree;
            let ancestors = DomAncestors {
                current: dom_tree.parent(node),
                tree: dom_tree,
            };
            tree.get_inherited_via_dom(node, prop_id, ancestors)
                .or_else(|| css_initial_value(prop_id))
        } else {
            tree.get_local(node, prop_id)
        }
    }

    /// Check if a node has a non-`none` border-style for the side
    /// corresponding to the given border-width property.
    fn has_border_style(&self, node: NodeId, width_prop_id: &PropertyId<'static>) -> bool {
        let style_prop_id = border_style_for_width(width_prop_id);
        // border-style lives in the Background group.
        let Some(prop) = self.background.get_local(node, &style_prop_id) else {
            return false;
        };
        !matches!(
            prop,
            Property::BorderTopStyle(LineStyle::None)
                | Property::BorderRightStyle(LineStyle::None)
                | Property::BorderBottomStyle(LineStyle::None)
                | Property::BorderLeftStyle(LineStyle::None)
        )
    }

    /// Get the DOM parent of a node, if any.
    pub fn dom_parent(&self, node: NodeId) -> Option<NodeId> {
        self.tree.parent(node)
    }

    /// Get all direct DOM children of a node.
    pub fn dom_children(&self, node: NodeId) -> Vec<NodeId> {
        self.tree.children(node)
    }

    /// Remove a single property from a node, routing it to the appropriate
    /// sparse tree based on its property group.
    ///
    /// Returns `true` if the property was present (and is now removed). Returns
    /// `false` when the property group cannot be classified or the property was
    /// not set on the node. Used by incremental re-styling to drop a property
    /// whose matching CSS rule went away — after removal, reads fall back to the
    /// sparse default / inherited value.
    pub fn remove_property(&self, node: NodeId, prop_id: &PropertyId<'static>) -> bool {
        let Some(group) = classify(prop_id) else {
            return false;
        };
        self.tree_for_group(group).remove_property(node, prop_id)
    }

    /// Enumerate every `PropertyId` currently set on a node across all groups.
    ///
    /// Concatenates the per-group property IDs from all five sparse trees.
    pub fn property_ids(&self, node: NodeId) -> Vec<PropertyId<'static>> {
        let mut ids = self.text.property_ids(node);
        ids.extend(self.background.property_ids(node));
        ids.extend(self.box_model.property_ids(node));
        ids.extend(self.layout.property_ids(node));
        ids.extend(self.position.property_ids(node));
        ids
    }

    /// Collect a node's set property ids into `out` (cleared first), reusing its
    /// capacity. Allocation-free twin of [`Self::property_ids`] for the hot
    /// restyle path, where a per-node `Vec` alloc dominated under parallelism.
    pub fn property_ids_into(&self, node: NodeId, out: &mut Vec<PropertyId<'static>>) {
        out.clear();
        out.extend(self.text.property_ids(node));
        out.extend(self.background.property_ids(node));
        out.extend(self.box_model.property_ids(node));
        out.extend(self.layout.property_ids(node));
        out.extend(self.position.property_ids(node));
    }

    /// Remove all properties for a node from every tree.
    pub fn clear_node(&self, node: NodeId) {
        self.text.remove_node(node);
        self.background.remove_node(node);
        self.box_model.remove_node(node);
        self.layout.remove_node(node);
        self.position.remove_node(node);
        if self.has_overrides.load(Ordering::Relaxed) {
            self.animation_overrides.remove(&node);
        }
    }
}

/// Return the CSS initial value for well-known inherited properties.
///
/// Per the CSS specification, inherited properties have defined initial
/// values that apply when no ancestor sets the property. This function
/// covers the Text property group (the only inherited group).
fn css_initial_value(prop_id: &PropertyId<'static>) -> Option<Property<'static>> {
    use lightningcss::properties::display::Visibility;
    use lightningcss::properties::font::{
        AbsoluteFontWeight, FontFamily, FontSize, FontStyle, FontWeight, GenericFontFamily,
        LineHeight,
    };
    use lightningcss::properties::text::TextAlign;
    use lightningcss::values::color::{CssColor, RGBA};
    use lightningcss::values::length::LengthValue;
    use lightningcss::values::percentage::DimensionPercentage;

    match prop_id {
        PropertyId::Color => Some(Property::Color(CssColor::RGBA(RGBA::new(0, 0, 0, 1.0)))),
        PropertyId::FontWeight => Some(Property::FontWeight(FontWeight::Absolute(
            AbsoluteFontWeight::Weight(400.0),
        ))),
        PropertyId::FontSize => Some(Property::FontSize(FontSize::Length(
            DimensionPercentage::Dimension(LengthValue::Px(16.0)),
        ))),
        PropertyId::LineHeight => Some(Property::LineHeight(LineHeight::Normal)),
        PropertyId::FontStyle => Some(Property::FontStyle(FontStyle::Normal)),
        PropertyId::FontFamily => Some(Property::FontFamily(vec![FontFamily::Generic(
            GenericFontFamily::SansSerif,
        )])),
        PropertyId::Visibility => Some(Property::Visibility(Visibility::Visible)),
        PropertyId::TextAlign => Some(Property::TextAlign(TextAlign::Start)),
        _ => None,
    }
}

/// Check if a property ID is a border-width property.
fn is_border_width_prop(prop_id: &PropertyId<'static>) -> bool {
    matches!(
        prop_id,
        PropertyId::BorderTopWidth
            | PropertyId::BorderRightWidth
            | PropertyId::BorderBottomWidth
            | PropertyId::BorderLeftWidth
    )
}

/// Get the corresponding border-style property ID for a border-width property.
///
/// Callers must ensure `prop_id` is a border-width property.
fn border_style_for_width(prop_id: &PropertyId<'static>) -> PropertyId<'static> {
    match prop_id {
        PropertyId::BorderRightWidth => PropertyId::BorderRightStyle,
        PropertyId::BorderBottomWidth => PropertyId::BorderBottomStyle,
        PropertyId::BorderLeftWidth => PropertyId::BorderLeftStyle,
        // BorderTopWidth and any other (unreachable in practice).
        _ => PropertyId::BorderTopStyle,
    }
}

/// Iterator over DOM ancestors using a `TreeAccess` reference.
struct DomAncestors<'tree> {
    current: Option<NodeId>,
    tree: &'tree Arc<dyn TreeAccess>,
}

impl Iterator for DomAncestors<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.current?;
        self.current = self.tree.parent(node);
        Some(node)
    }
}
