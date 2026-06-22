//! Paint pass: rasterize a laid-out page into an RGBA framebuffer.
//!
//! Walks the DOM in paint order (a node's background and borders first, then
//! its children on top), reading geometry from the [`LayoutState`] and computed
//! style from the [`Database`]/[`Styler`]. Backgrounds and borders are filled as
//! axis-aligned rectangles; text runs are shaped and rasterized with the same
//! cosmic-text font system the layout used (so glyph metrics match), blended
//! glyph-by-glyph via [`SwashCache`].
//!
//! Output is a plain non-premultiplied RGBA8 [`Canvas`] (source-over blended
//! over an opaque white base), encodable to PNG — the first visible rendering
//! of the engine, and the substrate a window backend blits to the screen.

use std::collections::HashMap;
use std::sync::Arc;

use cosmic_text::{Buffer, Color as CtColor, Metrics, Shaping, SwashCache};
use lightningcss::properties::Property;
use lightningcss::properties::PropertyId;
use lightningcss::properties::border::LineStyle;
use lightningcss::values::color::CssColor;
use rewrite_core::{Database, NodeId, StylerAccess, Subpixel};
use rewrite_css::{NodeStylerContext, Styler};
use rewrite_html::{DomTree, NodeData};
use rewrite_renderer::LayoutState;
use rewrite_text::{build_attrs, get_font_system};

/// An RGBA8 (non-premultiplied) framebuffer over an opaque white base.
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, row-major RGBA.
    pub data: Vec<u8>,
}

impl Canvas {
    /// A new opaque-white canvas.
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![255; (width as usize) * (height as usize) * 4],
        }
    }

    /// Source-over blend one pixel (`a` in `0.0..=1.0`). The base stays opaque,
    /// so only RGB are mixed.
    #[inline]
    fn blend(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: f32) {
        if a <= 0.0 || x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let a = a.min(1.0);
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let inv = 1.0 - a;
        self.data[idx] = (r as f32 * a + self.data[idx] as f32 * inv).round() as u8;
        self.data[idx + 1] = (g as f32 * a + self.data[idx + 1] as f32 * inv).round() as u8;
        self.data[idx + 2] = (b as f32 * a + self.data[idx + 2] as f32 * inv).round() as u8;
    }

    /// Source-over fill an axis-aligned rectangle (device-pixel rounded).
    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: Rgba) {
        if w <= 0.0 || h <= 0.0 || c.3 <= 0.0 {
            return;
        }
        let x0 = x.round() as i32;
        let y0 = y.round() as i32;
        let x1 = (x + w).round() as i32;
        let y1 = (y + h).round() as i32;
        for py in y0..y1 {
            for px in x0..x1 {
                self.blend(px, py, c.0, c.1, c.2, c.3);
            }
        }
    }

    /// Encode the canvas to a PNG file.
    pub fn write_png(&self, path: &std::path::Path) -> std::io::Result<()> {
        let file = std::fs::File::create(path)?;
        let w = std::io::BufWriter::new(file);
        let mut encoder = png::Encoder::new(w, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.data)?;
        Ok(())
    }
}

/// A decoded raster image (RGBA8, `width * height * 4` bytes).
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decoded images keyed by the `<img>` (or other replaced) element they belong
/// to. Built by the host (which has the network/runtime) and consumed here.
pub type ImageStore = HashMap<NodeId, DecodedImage>;

/// An (r, g, b, alpha-0..1) color.
type Rgba = (u8, u8, u8, f32);

/// Convert a CSS color to `Rgba`, resolving `currentColor` against `current`.
fn css_rgba(color: &CssColor, current: Option<Rgba>) -> Option<Rgba> {
    match color {
        CssColor::RGBA(c) => Some((c.red, c.green, c.blue, c.alpha as f32 / 255.0)),
        CssColor::CurrentColor => current,
        // LAB / predefined / float color spaces aren't converted yet.
        _ => None,
    }
}

/// The element's resolved `color` (inherited), defaulting to opaque black.
fn text_color(db: &Database, node: NodeId) -> Rgba {
    match db.get_property(node, &PropertyId::Color) {
        Some(Property::Color(c)) => css_rgba(&c, Some((0, 0, 0, 1.0))).unwrap_or((0, 0, 0, 1.0)),
        _ => (0, 0, 0, 1.0),
    }
}

/// The element's `background-color`, if it paints (set and not transparent).
fn background_color(db: &Database, node: NodeId) -> Option<Rgba> {
    match db.get_property(node, &PropertyId::BackgroundColor) {
        Some(Property::BackgroundColor(c)) => css_rgba(&c, None).filter(|c| c.3 > 0.0),
        _ => None,
    }
}

/// Paint a single border side if it has width and a visible style. `color_id`'s
/// value defaults to the element's `color` (CSS border-color initial value).
#[allow(clippy::too_many_arguments)]
fn paint_border_side(
    canvas: &mut Canvas,
    db: &Database,
    layout: &LayoutState,
    node: NodeId,
    width_id: PropertyId<'static>,
    style_id: PropertyId<'static>,
    color_id: PropertyId<'static>,
    fallback: Rgba,
    rect: (f32, f32, f32, f32),
) {
    let width = layout
        .get_property(node, &width_id)
        .map_or(0.0, Subpixel::to_f32);
    if width <= 0.0 {
        return;
    }
    // A `none`/`hidden` (or unset) border style paints nothing.
    let visible = matches!(
        db.get_property(node, &style_id),
        Some(Property::BorderTopStyle(s))
            | Some(Property::BorderBottomStyle(s))
            | Some(Property::BorderLeftStyle(s))
            | Some(Property::BorderRightStyle(s))
            if !matches!(s, LineStyle::None | LineStyle::Hidden)
    );
    if !visible {
        return;
    }
    let color = match db.get_property(node, &color_id) {
        Some(Property::BorderTopColor(c))
        | Some(Property::BorderBottomColor(c))
        | Some(Property::BorderLeftColor(c))
        | Some(Property::BorderRightColor(c)) => css_rgba(&c, Some(fallback)).unwrap_or(fallback),
        _ => fallback,
    };
    let _ = width; // width already encoded into `rect`
    canvas.fill_rect(rect.0, rect.1, rect.2, rect.3, color);
}

/// Paint the four borders of an element's border box.
fn paint_borders(
    canvas: &mut Canvas,
    db: &Database,
    layout: &LayoutState,
    node: NodeId,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) {
    let px = |id| layout.get_property(node, &id).map_or(0.0, Subpixel::to_f32);
    let (tw, bw, lw, rw) = (
        px(PropertyId::BorderTopWidth),
        px(PropertyId::BorderBottomWidth),
        px(PropertyId::BorderLeftWidth),
        px(PropertyId::BorderRightWidth),
    );
    if tw + bw + lw + rw <= 0.0 {
        return;
    }
    let fallback = text_color(db, node);
    paint_border_side(
        canvas,
        db,
        layout,
        node,
        PropertyId::BorderTopWidth,
        PropertyId::BorderTopStyle,
        PropertyId::BorderTopColor,
        fallback,
        (x, y, w, tw),
    );
    paint_border_side(
        canvas,
        db,
        layout,
        node,
        PropertyId::BorderBottomWidth,
        PropertyId::BorderBottomStyle,
        PropertyId::BorderBottomColor,
        fallback,
        (x, y + h - bw, w, bw),
    );
    paint_border_side(
        canvas,
        db,
        layout,
        node,
        PropertyId::BorderLeftWidth,
        PropertyId::BorderLeftStyle,
        PropertyId::BorderLeftColor,
        fallback,
        (x, y, lw, h),
    );
    paint_border_side(
        canvas,
        db,
        layout,
        node,
        PropertyId::BorderRightWidth,
        PropertyId::BorderRightStyle,
        PropertyId::BorderRightColor,
        fallback,
        (x + w - rw, y, rw, h),
    );
}

/// Children of `node` in DOM (paint) order. `DomTree::children` yields reverse
/// DOM order, so reverse it back.
fn children_in_order(tree: &DomTree, node: NodeId) -> Vec<NodeId> {
    let mut kids: Vec<NodeId> = tree.children(node).collect();
    kids.reverse();
    kids
}

/// Context threaded through the recursive paint walk.
struct Ctx<'a> {
    tree: &'a DomTree,
    styler: Arc<Styler>,
    db: Arc<Database>,
    layout: &'a LayoutState,
    images: &'a ImageStore,
    vw: u32,
    vh: u32,
    swash: SwashCache,
}

/// Paint a laid-out page into a fresh [`Canvas`]. `images` supplies decoded
/// raster data for replaced elements (`<img>`); pass an empty map to skip them.
pub fn paint_page(
    tree: &DomTree,
    styler: Arc<Styler>,
    db: Arc<Database>,
    layout: &LayoutState,
    images: &ImageStore,
    vw: u32,
    vh: u32,
) -> Canvas {
    let mut canvas = Canvas::new(vw, vh);
    let mut ctx = Ctx {
        tree,
        styler,
        db,
        layout,
        images,
        vw,
        vh,
        swash: SwashCache::new(),
    };
    paint_node(NodeId(0), &mut ctx, &mut canvas);
    canvas
}

/// Blit `img` scaled (nearest-neighbor) into the device rect `(x, y, w, h)`.
fn blit_image(canvas: &mut Canvas, img: &DecodedImage, x: f32, y: f32, w: f32, h: f32) {
    if w <= 0.0 || h <= 0.0 || img.width == 0 || img.height == 0 {
        return;
    }
    let (x0, y0) = (x.round() as i32, y.round() as i32);
    let (dw, dh) = (w.round() as i32, h.round() as i32);
    for dy in 0..dh {
        let sy = ((dy as f32 / dh as f32) * img.height as f32) as u32;
        let sy = sy.min(img.height - 1);
        for dx in 0..dw {
            let sx = ((dx as f32 / dw as f32) * img.width as f32) as u32;
            let sx = sx.min(img.width - 1);
            let i = ((sy * img.width + sx) * 4) as usize;
            let (r, g, b, a) = (
                img.rgba[i],
                img.rgba[i + 1],
                img.rgba[i + 2],
                img.rgba[i + 3],
            );
            canvas.blend(x0 + dx, y0 + dy, r, g, b, a as f32 / 255.0);
        }
    }
}

fn paint_node(node: NodeId, ctx: &mut Ctx<'_>, canvas: &mut Canvas) {
    match ctx.tree.get_node(node) {
        Some(NodeData::Element { .. }) => {
            let b = ctx.layout.get_node(node);
            if let (Some(x), Some(y), Some(w), Some(h)) = (b.x, b.y, b.width, b.height) {
                let (xf, yf, wf, hf) = (x.to_f32(), y.to_f32(), w.to_f32(), h.to_f32());
                if let Some(bg) = background_color(&ctx.db, node) {
                    canvas.fill_rect(xf, yf, wf, hf, bg);
                }
                if let Some(img) = ctx.images.get(&node) {
                    blit_image(canvas, img, xf, yf, wf, hf);
                }
                paint_borders(canvas, &ctx.db, ctx.layout, node, xf, yf, wf, hf);
            }
            for child in children_in_order(ctx.tree, node) {
                paint_node(child, ctx, canvas);
            }
        }
        Some(NodeData::Text(text)) => {
            let text = text.to_string();
            paint_text(node, &text, ctx, canvas);
        }
        Some(NodeData::Document) => {
            for child in children_in_order(ctx.tree, node) {
                paint_node(child, ctx, canvas);
            }
        }
        _ => {}
    }
}

/// Shape and rasterize a text node at its laid-out box.
fn paint_text(node: NodeId, text: &str, ctx: &mut Ctx<'_>, canvas: &mut Canvas) {
    if text.trim().is_empty() {
        return;
    }
    let b = ctx.layout.get_node(node);
    let (Some(x), Some(y), Some(w), Some(h)) = (b.x, b.y, b.width, b.height) else {
        return;
    };
    let (ox, oy, wf, hf) = (x.to_f32(), y.to_f32(), w.to_f32(), h.to_f32());
    if wf <= 0.0 || hf <= 0.0 {
        return;
    }

    // Font properties come from the text node's parent (text inherits them).
    let parent = ctx.tree.parent(node).unwrap_or(node);
    let pctx = NodeStylerContext::new(ctx.styler.clone(), ctx.db.clone(), parent, ctx.vw, ctx.vh);
    let font_size = pctx
        .get_property(&PropertyId::FontSize)
        .map_or(16.0, Subpixel::to_f32);
    if font_size <= 0.0 {
        return;
    }
    let (r, g, bl, _a) = text_color(&ctx.db, parent);

    let family = ctx.db.get_property(parent, &PropertyId::FontFamily);
    let weight = ctx.db.get_property(parent, &PropertyId::FontWeight);
    let style = ctx.db.get_property(parent, &PropertyId::FontStyle);
    let attrs = build_attrs(family.as_ref(), weight.as_ref(), style.as_ref());

    // Line height = the text node's box height (what the layout used), so glyph
    // baselines land where layout placed them.
    let line_height = hf.max(font_size);
    let font_sys = get_font_system();
    let mut fs = font_sys.lock().unwrap_or_else(|e| e.into_inner());

    let mut buffer = Buffer::new(&mut fs, Metrics::new(font_size, line_height));
    buffer.set_size(&mut fs, Some(wf.ceil()), None);
    buffer.set_text(&mut fs, text, &attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(&mut fs, false);

    let color = CtColor::rgba(r, g, bl, 255);
    buffer.draw(&mut fs, &mut ctx.swash, color, |gx, gy, gw, gh, c| {
        let alpha = c.a() as f32 / 255.0;
        if alpha <= 0.0 {
            return;
        }
        for dy in 0..gh as i32 {
            for dx in 0..gw as i32 {
                canvas.blend(
                    ox as i32 + gx + dx,
                    oy as i32 + gy + dy,
                    c.r(),
                    c.g(),
                    c.b(),
                    alpha,
                );
            }
        }
    });
}
