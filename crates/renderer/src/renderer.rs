//! Main renderer.

use lightningcss::properties::{Property, PropertyId};
use rewrite_core::{
    Axis, Database, DomBroadcast, Formula, LayoutEnv, NodeId, PropertyGroup, ResolveContext,
    StylerAccess, Subpixel, Subscriber, classify_property,
};
use rewrite_css::{NodeStylerContext, Styler};
use rewrite_layout::{offset_query, property_query, size_query};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Computed layout box values for a single node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ComputedBox {
    pub width: Option<Subpixel>,
    pub height: Option<Subpixel>,
    pub x: Option<Subpixel>,
    pub y: Option<Subpixel>,
}

/// Create a `NodeStylerContext` from shared state.
fn make_ctx(
    styler: &Arc<Styler>,
    db: &Arc<Database>,
    node: NodeId,
    vw: u32,
    vh: u32,
) -> NodeStylerContext {
    NodeStylerContext::new(styler.clone(), db.clone(), node, vw, vh)
}

/// Adapter giving the resolver what it needs to drive change propagation: a
/// styler for any node and that node's selected layout formulas. Borrows the
/// shared styler/db so it can be built per propagation without cloning state.
struct RenderEnv<'a> {
    styler: &'a Arc<Styler>,
    db: &'a Arc<Database>,
    vw: u32,
    vh: u32,
}

impl LayoutEnv for RenderEnv<'_> {
    fn styler(&self, node: NodeId) -> Box<dyn StylerAccess> {
        Box::new(make_ctx(self.styler, self.db, node, self.vw, self.vh))
    }

    fn active_formulas(&self, node: NodeId) -> Vec<&'static Formula> {
        let ctx = make_ctx(self.styler, self.db, node, self.vw, self.vh);
        LayoutState::active_formulas(&ctx)
    }
}

/// Persistent layout state that owns a `ResolveContext`. The resolver's
/// reverse-dependency graph is the single source of truth for what is stale;
/// this struct holds no separate per-node formula tracking.
pub struct LayoutState {
    ctx: ResolveContext,
    styler: Arc<Styler>,
    db: Arc<Database>,
}

impl LayoutState {
    /// Create a new layout state.
    pub fn new(
        styler: Arc<Styler>,
        db: Arc<Database>,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Self {
        Self {
            ctx: ResolveContext::new(viewport_width, viewport_height),
            styler,
            db,
        }
    }

    /// Read a node's layout values from the cache.
    ///
    /// Values are maintained eagerly: every property/DOM change immediately
    /// invalidates and re-resolves the affected nodes, so reads are pure
    /// cache lookups with no computation.
    pub fn get_node(&self, node: NodeId) -> ComputedBox {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(&self.styler, &self.db, node, vw, vh);
        let mut result = ComputedBox::default();

        if let Some(formula) = size_query(&query_ctx, Axis::Horizontal) {
            result.width = self.ctx.get_cached(formula, node);
        }
        if let Some(formula) = size_query(&query_ctx, Axis::Vertical) {
            result.height = self.ctx.get_cached(formula, node);
        }
        if let Some(formula) = offset_query(&query_ctx, Axis::Horizontal) {
            result.x = self.ctx.get_cached(formula, node);
        }
        if let Some(formula) = offset_query(&query_ctx, Axis::Vertical) {
            result.y = self.ctx.get_cached(formula, node);
        }

        result
    }

    /// All box-model properties that serialization may read.
    const BOX_MODEL_PROPS: [PropertyId<'static>; 12] = [
        PropertyId::MarginTop,
        PropertyId::MarginRight,
        PropertyId::MarginBottom,
        PropertyId::MarginLeft,
        PropertyId::PaddingTop,
        PropertyId::PaddingRight,
        PropertyId::PaddingBottom,
        PropertyId::PaddingLeft,
        PropertyId::BorderTopWidth,
        PropertyId::BorderRightWidth,
        PropertyId::BorderBottomWidth,
        PropertyId::BorderLeftWidth,
    ];

    /// The active layout formulas for a node (width, height, x, y, and the
    /// box-model properties serialization reads), in resolution order.
    fn active_formulas(ctx: &NodeStylerContext) -> Vec<&'static Formula> {
        let mut fs = Vec::new();
        fs.extend(size_query(ctx, Axis::Horizontal));
        fs.extend(size_query(ctx, Axis::Vertical));
        fs.extend(offset_query(ctx, Axis::Horizontal));
        fs.extend(offset_query(ctx, Axis::Vertical));
        for prop_id in &Self::BOX_MODEL_PROPS {
            fs.extend(property_query(ctx, prop_id));
        }
        fs
    }

    // ========================================================================
    // Event handlers
    // ========================================================================

    /// Whether a property can affect any layout geometry (size, offset, or
    /// box-model) under the current formula model. Purely visual properties
    /// (colors, backgrounds, opacity, text-align, etc.) never feed a layout
    /// formula, so notifications for them can skip the incremental relayout
    /// entirely — avoiding the ~20 cascade queries the slow path performs.
    fn affects_layout(prop_id: &PropertyId<'static>) -> bool {
        use PropertyId::{
            BorderBottomStyle, BorderLeftStyle, BorderRightStyle, BorderStyle, BorderTopStyle,
            Font, FontFamily, FontSize, FontStyle, FontWeight, LineHeight,
        };
        match prop_id {
            // Font + line-height feed text measurement (InlineMeasure) and are
            // inherited, so descendants' text-dependent formulas need them.
            FontSize | FontFamily | FontWeight | FontStyle | Font | LineHeight => true,
            // border-style gates border-width: CSS computes border-width to 0
            // when the corresponding border-style is `none` (see Database).
            BorderTopStyle | BorderRightStyle | BorderBottomStyle | BorderLeftStyle
            | BorderStyle => true,
            // Box model, layout mode, and positioning groups drive geometry.
            _ => matches!(
                classify_property(prop_id),
                Some(PropertyGroup::BoxModel | PropertyGroup::Layout | PropertyGroup::Position)
            ),
        }
    }

    /// Whether a property is inherited (so a change flows to descendants).
    /// Only the layout-affecting inherited properties — fonts and
    /// line-height, which feed text measurement and `em` lengths.
    fn is_inherited(prop_id: &PropertyId<'static>) -> bool {
        matches!(
            prop_id,
            PropertyId::FontSize
                | PropertyId::FontFamily
                | PropertyId::FontWeight
                | PropertyId::FontStyle
                | PropertyId::Font
                | PropertyId::LineHeight
        )
    }

    /// Collect `node` and all DOM descendants into `out`.
    fn collect_subtree(&self, node: NodeId, out: &mut Vec<NodeId>) {
        out.push(node);
        for child in self.db.dom_children(node) {
            self.collect_subtree(child, out);
        }
    }

    /// Handle a CSS property change on a node.
    ///
    /// Seeds the property's dependency anchor `(node, sentinel(prop))` and
    /// propagates the change through the dependency graph with an equality
    /// cutoff: each entry that read this property is recomputed, and only those
    /// whose value actually changes propagate to their own readers. This
    /// touches exactly the formulas and measurements that the change moves —
    /// including reads hidden in query functions (display/position) and the
    /// value resolver (em/rem/%) — and stops the moment a change is absorbed.
    pub fn on_property_change(&mut self, node: NodeId, property: &Property<'static>) {
        let prop_id = property.property_id();

        // Fast gate: purely visual properties (colors, backgrounds, etc.)
        // never feed a layout formula, so skip relayout entirely.
        if !Self::affects_layout(&prop_id) {
            return;
        }

        // Skip nodes not yet attached to the DOM. An unparented node (inline
        // styles applied at CreateNode, before AppendChild) would resolve its
        // size/offset against the wrong context (it looks like the root),
        // caching entries under formulas it won't use once parented. It is
        // resolved correctly in `on_node_created` when attached.
        if self.db.dom_parent(node).is_none() {
            return;
        }

        // The dependency anchor for this property on this node. Inherited
        // properties also flow to descendants (their text measurement / `em`
        // lengths read the inherited value), so seed the same anchor on each
        // descendant — this reaches only the inheritance-dependent reads, not
        // the whole subtree's layout.
        let mut seeds = vec![ResolveContext::css_key(node, &prop_id)];
        if Self::is_inherited(&prop_id) {
            let mut subtree = Vec::new();
            self.collect_subtree(node, &mut subtree);
            seeds.extend(
                subtree
                    .into_iter()
                    .map(|d| ResolveContext::css_key(d, &prop_id)),
            );
        }

        let env = RenderEnv {
            styler: &self.styler,
            db: &self.db,
            vw: self.ctx.viewport_width,
            vh: self.ctx.viewport_height,
        };
        self.ctx.propagate(&seeds, &env);
    }

    /// Handle a new DOM node being attached to its parent.
    ///
    /// First resolve the new node itself — it has no inbound edges yet (nothing
    /// has read it), so propagation alone would never reach it. Then seed the
    /// parent's child-set key and propagate: a new child changes exactly the
    /// parent's *child set*, so this reaches precisely the formulas that iterate
    /// its children — block height, flex container sizes, the flex batch,
    /// sibling offset-sums — cutting off wherever a value is unaffected.
    pub fn on_node_created(&mut self, node: NodeId, parent: NodeId) {
        self.resolve_node(node);
        let env = RenderEnv {
            styler: &self.styler,
            db: &self.db,
            vw: self.ctx.viewport_width,
            vh: self.ctx.viewport_height,
        };
        self.ctx
            .propagate(&[ResolveContext::children_key(parent)], &env);
    }

    /// Resolve a single node's active layout formulas from scratch, populating
    /// the cache and establishing its dependency edges. Used to bring a brand-
    /// new node into the graph; thereafter it is maintained by propagation.
    fn resolve_node(&mut self, node: NodeId) {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(&self.styler, &self.db, node, vw, vh);
        // Capture the formula-selection reads (e.g. `size_query` reading the
        // parent's display to detect a flex context) under a selection reader,
        // so a later change to those properties re-selects this node.
        self.ctx.begin_selection(node);
        let formulas = Self::active_formulas(&query_ctx);
        self.ctx.end_selection();
        for f in formulas {
            self.ctx.resolve(f, node, &query_ctx);
        }
    }

    /// Read a box-model property value for a node from the cache.
    pub fn get_property(&self, node: NodeId, prop_id: &PropertyId<'static>) -> Option<Subpixel> {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(&self.styler, &self.db, node, vw, vh);
        let formula = property_query(&query_ctx, prop_id)?;
        self.ctx.get_cached(formula, node)
    }
}

/// Renderer that receives property notifications and manages layout/GPU state.
pub struct Renderer {
    /// Persistent layout state with incremental resolution.
    layout: Mutex<LayoutState>,
    /// Viewport width in pixels.
    viewport_width: AtomicU32,
    /// Viewport height in pixels.
    viewport_height: AtomicU32,
}

impl Renderer {
    pub fn new(styler: Arc<Styler>, db: Arc<Database>) -> Self {
        Self {
            layout: Mutex::new(LayoutState::new(styler, db, 0, 0)),
            viewport_width: AtomicU32::new(0),
            viewport_height: AtomicU32::new(0),
        }
    }

    /// Set the viewport dimensions.
    pub fn set_viewport(&self, width: u32, height: u32) {
        self.viewport_width.store(width, Ordering::Relaxed);
        self.viewport_height.store(height, Ordering::Relaxed);
    }

    /// Get the current viewport width.
    pub fn viewport_width(&self) -> u32 {
        self.viewport_width.load(Ordering::Relaxed)
    }

    /// Get the current viewport height.
    pub fn viewport_height(&self) -> u32 {
        self.viewport_height.load(Ordering::Relaxed)
    }
}

impl Subscriber for Renderer {
    fn on_property(&self, node: NodeId, property: &Property<'static>) {
        let mut layout = self.layout.lock().expect("lock poisoned");
        layout.on_property_change(node, property);
    }

    fn on_dom(&self, update: DomBroadcast) {
        match update {
            DomBroadcast::CreateNode { node, parent } => {
                let mut layout = self.layout.lock().expect("lock poisoned");
                layout.on_node_created(node, parent);
            }
        }
    }
}
