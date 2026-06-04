//! Main renderer.

use lightningcss::properties::{Property, PropertyId};
use rewrite_core::{
    Axis, Database, DomBroadcast, Formula, NodeId, PropertyGroup, ResolveContext, StylerFactory,
    Subpixel, Subscriber, classify_property,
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

/// Persistent layout state that owns a `ResolveContext`. Layout is fully
/// demand-driven: values are pulled (and memoized) on read; a property change
/// only bumps the resolver's revision, and the next read revalidates.
pub struct LayoutState {
    ctx: ResolveContext,
    styler: Arc<Styler>,
    db: Arc<Database>,
    /// Nodes created during parsing, deferred until `finalize`, where the whole
    /// tree is pulled once. Deferring avoids resolving against partial sibling/
    /// descendant info while styles are still streaming in.
    deferred: Vec<(NodeId, NodeId)>,
    /// Set once `finalize` has run. Until then, property changes are ignored
    /// (the initial pull at `finalize` resolves everything from final state).
    finalized: bool,
}

impl LayoutState {
    /// Create a new layout state.
    pub fn new(
        styler: Arc<Styler>,
        db: Arc<Database>,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Self {
        // The resolver builds stylers for arbitrary nodes (during validation)
        // via this factory over the shared styler/db.
        let factory_styler = styler.clone();
        let factory_db = db.clone();
        let factory: StylerFactory = Box::new(move |node| {
            Box::new(NodeStylerContext::new(
                factory_styler.clone(),
                factory_db.clone(),
                node,
                viewport_width,
                viewport_height,
            ))
        });
        Self {
            ctx: ResolveContext::new(viewport_width, viewport_height, factory),
            styler,
            db,
            deferred: Vec::new(),
            finalized: false,
        }
    }

    /// Number of materialized resolver cache entries (working-set profiling).
    pub fn entry_count(&self) -> usize {
        self.ctx.entry_count()
    }

    /// Cache-entry histogram by `Formula` variant (working-set profiling).
    pub fn entry_histogram(&self) -> Vec<(&'static str, usize)> {
        self.ctx.entry_histogram()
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

        // Demand-driven read: `resolve` validates each value against the current
        // revision (reusing it when unchanged, recomputing only what a prior
        // mutation actually moved). Re-selecting the formula here (size_query/
        // offset_query) also picks up display/position changes for free.
        if let Some(formula) = size_query(&query_ctx, Axis::Horizontal) {
            result.width = self.ctx.resolve(formula, node, &query_ctx);
        }
        if let Some(formula) = size_query(&query_ctx, Axis::Vertical) {
            result.height = self.ctx.resolve(formula, node, &query_ctx);
        }
        if let Some(formula) = offset_query(&query_ctx, Axis::Horizontal) {
            result.x = self.ctx.resolve(formula, node, &query_ctx);
        }
        if let Some(formula) = offset_query(&query_ctx, Axis::Vertical) {
            result.y = self.ctx.resolve(formula, node, &query_ctx);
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
        // During parsing nothing is resolved (every node is deferred); the
        // initial pull at `finalize` resolves the whole tree from final state,
        // so pre-finalize property changes need no handling.
        if !self.finalized {
            return;
        }

        let prop_id = property.property_id();

        // Fast gate: purely visual properties (colors, backgrounds, etc.)
        // never feed a layout formula, so skip relayout entirely.
        if !Self::affects_layout(&prop_id) {
            return;
        }

        // Skip nodes not yet attached to the DOM.
        if self.db.dom_parent(node).is_none() {
            return;
        }

        // Demand-driven invalidation: bump the resolver's revision and stamp the
        // changed input anchor(s). Nothing recomputes now — the next read
        // revalidates and recomputes only what actually moved. Inherited
        // properties also feed descendants' text/`em` reads, so stamp the same
        // anchor on each descendant.
        let mut anchors = vec![ResolveContext::css_key(node, &prop_id)];
        if Self::is_inherited(&prop_id) {
            let mut subtree = Vec::new();
            self.collect_subtree(node, &mut subtree);
            anchors.extend(
                subtree
                    .into_iter()
                    .map(|d| ResolveContext::css_key(d, &prop_id)),
            );
        }
        self.ctx.invalidate_inputs(&anchors);
    }

    /// Handle a new DOM node being attached to its parent. During parsing the
    /// node is simply deferred; `finalize` pulls the whole tree once. After
    /// finalize, a structural change bumps the parent's child-set anchor so the
    /// next read of child-set-dependent formulas revalidates.
    pub fn on_node_created(&mut self, node: NodeId, parent: NodeId) {
        if self.finalized {
            self.ctx
                .invalidate_inputs(&[ResolveContext::children_key(parent)]);
            // Bring the new node's own entries into the graph on next read by
            // deferring an immediate pull; reads go through `get_node`/`resolve`.
            let _ = node;
            return;
        }
        self.deferred.push((node, parent));
    }

    /// Drain deferred nodes once parsing is complete: pull every node's layout
    /// formulas once. This is a pure demand-driven pass — each formula
    /// recursively pulls and memoizes its inputs; there is no eager push.
    pub fn finalize(&mut self) {
        let deferred = std::mem::take(&mut self.deferred);
        for (node, _) in &deferred {
            self.resolve_node(*node);
        }
        self.finalized = true;
    }

    /// Resolve a single node's active layout formulas, populating the cache and
    /// its forward dependency edges.
    fn resolve_node(&self, node: NodeId) {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(&self.styler, &self.db, node, vw, vh);
        let formulas = Self::active_formulas(&query_ctx);
        for f in formulas {
            self.ctx.resolve(f, node, &query_ctx);
        }
    }

    /// Read a box-model property value for a node, validated against the current
    /// revision (demand-driven, like [`Self::get_node`]).
    pub fn get_property(&self, node: NodeId, prop_id: &PropertyId<'static>) -> Option<Subpixel> {
        let vw = self.ctx.viewport_width;
        let vh = self.ctx.viewport_height;
        let query_ctx = make_ctx(&self.styler, &self.db, node, vw, vh);
        let formula = property_query(&query_ctx, prop_id)?;
        self.ctx.resolve(formula, node, &query_ctx)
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

    fn on_finalize(&self) {
        self.layout.lock().expect("lock poisoned").finalize();
    }
}
