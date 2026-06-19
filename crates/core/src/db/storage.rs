//! Database for CSS property storage.
//!
//! Properties are stored in sparse trees grouped by domain (text,
//! background, box model, layout mode, position). Only DOM nodes
//! that have at least one property in a group appear in that group's
//! tree, so unused nodes take zero memory.

use crate::db::property_group::{PropertyGroup, classify};
use crate::db::sparse_tree::SparseTree;
use crate::db::tree_access::TreeAccess;
use crate::{NodeId, Specificity, record_css_read};
use lightningcss::properties::border::LineStyle;
use lightningcss::properties::{Property, PropertyId};
use std::sync::Arc;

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
        }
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
    #[allow(
        clippy::needless_pass_by_value,
        reason = "matches lightningcss property_id() API"
    )]
    pub fn get_property(
        &self,
        node: NodeId,
        prop_id: PropertyId<'static>,
    ) -> Option<Property<'static>> {
        // CSS spec: border-width computes to 0 when border-style is none.
        // The border-width value therefore depends on the border-style; record
        // that read so a border-style change invalidates the width read (the
        // gating happens here, bypassing the styler's `get_property`).
        if is_border_width_prop(&prop_id) {
            crate::record_css_read(node, &border_style_for_width(&prop_id));
            if !self.has_border_style(node, &prop_id) {
                return None;
            }
        }

        let group = classify(&prop_id)?;
        let tree = self.tree_for_group(group);

        if group.is_inherited() {
            let dom_tree = &self.tree;
            let ancestors = DomAncestors {
                current: dom_tree.parent(node),
                tree: dom_tree,
            };
            tree.get_inherited_via_dom(node, &prop_id, ancestors)
                .or_else(|| css_initial_value(&prop_id))
        } else {
            tree.get_local(node, &prop_id)
        }
    }

    /// Borrow-based [`Self::get_property`]: resolve the cascaded/inherited value
    /// and pass it **by reference** to `f` instead of cloning the (large)
    /// `Property` enum out. This is the hot layout-read path — every length read
    /// during a layout pull went through `get_property`'s clone; borrowing
    /// removes that per-read copy. Mirrors `get_property`'s logic exactly
    /// (border-width computed-value gating, group routing, inheritance walk,
    /// CSS initial-value fallback). `f` runs while a per-node read guard is held,
    /// so it must not write the same node's property group (layout reads don't).
    pub fn with_property<R>(
        &self,
        node: NodeId,
        prop_id: &PropertyId<'static>,
        f: impl FnOnce(&Property<'static>) -> R,
    ) -> Option<R> {
        if is_border_width_prop(prop_id) {
            record_css_read(node, &border_style_for_width(prop_id));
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
            match tree.inherited_local(node, prop_id, ancestors) {
                Some(local) => tree.with_at_local(local, prop_id, f),
                // No ancestor sets it: fall back to the CSS initial value, built
                // on the stack and borrowed (still no per-read clone of a stored
                // value; the initial only allocates for the rare miss).
                None => css_initial_value(prop_id).map(|init| f(&init)),
            }
        } else {
            tree.with_local(node, prop_id, f)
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

    /// Remove all properties for a node from every tree.
    pub fn clear_node(&self, node: NodeId) {
        self.text.remove_node(node);
        self.background.remove_node(node);
        self.box_model.remove_node(node);
        self.layout.remove_node(node);
        self.position.remove_node(node);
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
