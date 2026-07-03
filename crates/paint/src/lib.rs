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

pub mod svg;
mod blend;
mod clip_path;
mod filter;
mod text_decoration;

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

    /// A new fully-transparent canvas (an isolated layer, e.g. for `opacity`).
    pub(crate) fn transparent(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            data: vec![0; (width as usize) * (height as usize) * 4],
        }
    }

    /// Straight-alpha source-over blend of one pixel (`a` in `0.0..=1.0`). Tracks
    /// the destination alpha, so it is correct over both the opaque page base
    /// (alpha stays 255) and a transparent layer.
    #[inline]
    pub(crate) fn blend(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: f32) {
        if a <= 0.0 || x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        let a = a.min(1.0);
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let da = self.data[idx + 3] as f32 / 255.0;
        let out_a = a + da * (1.0 - a);
        if out_a <= 0.0 {
            return;
        }
        let mix =
            |sc: u8, dc: u8| ((sc as f32 * a + dc as f32 * da * (1.0 - a)) / out_a).round() as u8;
        self.data[idx] = mix(r, self.data[idx]);
        self.data[idx + 1] = mix(g, self.data[idx + 1]);
        self.data[idx + 2] = mix(b, self.data[idx + 2]);
        self.data[idx + 3] = (out_a * 255.0).round() as u8;
    }

    /// Bilinear straight-alpha sample of `layer` at `(sx, sy)` (premultiplied
    /// internally to avoid edge fringing). Returns `(r, g, b, alpha-0..1)`.
    pub(crate) fn sample_bilinear(layer: &Canvas, sx: f32, sy: f32) -> (u8, u8, u8, f32) {
        let x0 = sx.floor();
        let y0 = sy.floor();
        let fx = sx - x0;
        let fy = sy - y0;
        let mut pr = 0.0;
        let mut pg = 0.0;
        let mut pb = 0.0;
        let mut pa = 0.0;
        for (ox, wx) in [(0i32, 1.0 - fx), (1, fx)] {
            for (oy, wy) in [(0i32, 1.0 - fy), (1, fy)] {
                let w = wx * wy;
                if w <= 0.0 {
                    continue;
                }
                let x = x0 as i32 + ox;
                let y = y0 as i32 + oy;
                if x < 0 || y < 0 || x >= layer.width as i32 || y >= layer.height as i32 {
                    continue;
                }
                let i = ((y as usize) * (layer.width as usize) + (x as usize)) * 4;
                let a = layer.data[i + 3] as f32 / 255.0;
                pr += layer.data[i] as f32 * a * w;
                pg += layer.data[i + 1] as f32 * a * w;
                pb += layer.data[i + 2] as f32 * a * w;
                pa += a * w;
            }
        }
        if pa <= 0.0 {
            return (0, 0, 0, 0.0);
        }
        ((pr / pa) as u8, (pg / pa) as u8, (pb / pa) as u8, pa)
    }

    /// Composite an isolated `layer` onto this canvas through a 2D affine
    /// transform (`opacity` applied too) — used for `transform: scale/rotate/...`.
    fn composite_transformed(&mut self, layer: &Canvas, t: &Affine, opacity: f32) {
        // Forward-map the source rect's corners to find the dest AABB.
        let fwd = |x: f32, y: f32| {
            let dx = x - t.origin.0;
            let dy = y - t.origin.1;
            (
                t.origin.0 + t.m[0] * dx + t.m[2] * dy,
                t.origin.1 + t.m[1] * dx + t.m[3] * dy,
            )
        };
        let r = t.src;
        let corners = [
            fwd(r.x, r.y),
            fwd(r.x + r.w, r.y),
            fwd(r.x, r.y + r.h),
            fwd(r.x + r.w, r.y + r.h),
        ];
        let minx = corners.iter().map(|c| c.0).fold(f32::MAX, f32::min).floor() as i32 - 1;
        let miny = corners.iter().map(|c| c.1).fold(f32::MAX, f32::min).floor() as i32 - 1;
        let maxx = corners.iter().map(|c| c.0).fold(f32::MIN, f32::max).ceil() as i32 + 1;
        let maxy = corners.iter().map(|c| c.1).fold(f32::MIN, f32::max).ceil() as i32 + 1;
        for py in miny..maxy {
            for px in minx..maxx {
                // Inverse-map this dest pixel back into the layer.
                let dx = px as f32 + 0.5 - t.origin.0;
                let dy = py as f32 + 0.5 - t.origin.1;
                let sx = t.origin.0 + t.inv[0] * dx + t.inv[2] * dy;
                let sy = t.origin.1 + t.inv[1] * dx + t.inv[3] * dy;
                let (cr, cg, cb, ca) = Self::sample_bilinear(layer, sx - 0.5, sy - 0.5);
                if ca <= 0.0 {
                    continue;
                }
                self.blend(px, py, cr, cg, cb, ca * opacity);
            }
        }
    }

    /// Composite an isolated `layer` (same dimensions) onto this canvas at a
    /// global `opacity` — the CSS group-opacity operation.
    pub(crate) fn composite(&mut self, layer: &Canvas, opacity: f32) {
        if opacity <= 0.0 {
            return;
        }
        let n = (self.width as usize) * (self.height as usize);
        for i in 0..n {
            let la = layer.data[i * 4 + 3] as f32 / 255.0 * opacity;
            if la <= 0.0 {
                continue;
            }
            let (x, y) = (
                (i as u32 % self.width) as i32,
                (i as u32 / self.width) as i32,
            );
            self.blend(
                x,
                y,
                layer.data[i * 4],
                layer.data[i * 4 + 1],
                layer.data[i * 4 + 2],
                la,
            );
        }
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

    /// Source-over fill a rounded rectangle (per-corner radii `[tl,tr,br,bl]`),
    /// anti-aliased at the corners, optionally intersected with `clip`.
    pub(crate) fn fill_round_rect(&mut self, rect: RectF, radii: [f32; 4], c: Rgba, clip: Option<&Clip>) {
        if rect.w <= 0.0 || rect.h <= 0.0 || c.3 <= 0.0 {
            return;
        }
        let x0 = rect.x.floor() as i32 - 1;
        let y0 = rect.y.floor() as i32 - 1;
        let x1 = (rect.x + rect.w).ceil() as i32 + 1;
        let y1 = (rect.y + rect.h).ceil() as i32 + 1;
        for py in y0..y1 {
            for px in x0..x1 {
                let mut cov = round_rect_coverage(px as f32 + 0.5, py as f32 + 0.5, rect, radii);
                if cov <= 0.0 {
                    continue;
                }
                if let Some(clip) = clip {
                    cov *= clip.coverage(px as f32 + 0.5, py as f32 + 0.5);
                    if cov <= 0.0 {
                        continue;
                    }
                }
                self.blend(px, py, c.0, c.1, c.2, c.3 * cov);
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
pub(crate) type Rgba = (u8, u8, u8, f32);

/// A float rectangle in device pixels.
#[derive(Clone, Copy, Default)]
pub(crate) struct RectF {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) h: f32,
}

/// A rounded-rectangle clip region (for `overflow` and rounded image/content
/// clipping). `coverage` is the anti-aliased inside-ness of a sample point.
/// Maximum nested clip depth tracked exactly; deeper clips replace the
/// innermost entry (overflow nesting this deep is vanishingly rare).
const CLIP_MAX: usize = 8;

/// An intersection of rounded-rect clips (the active overflow ancestors). A
/// sample's coverage is the product of each clip's coverage, so nested
/// `overflow:hidden` boxes all constrain descendants. Kept `Copy` (inline
/// array) so it threads cheaply through the paint walk.
#[derive(Clone, Copy)]
pub(crate) struct Clip {
    rects: [(RectF, [f32; 4]); CLIP_MAX],
    len: usize,
}

impl Clip {
    fn single(rect: RectF, radii: [f32; 4]) -> Self {
        let mut rects = [(RectF::default(), [0.0; 4]); CLIP_MAX];
        rects[0] = (rect, radii);
        Self { rects, len: 1 }
    }

    /// A new clip that also intersects `rect`/`radii`.
    fn push(mut self, rect: RectF, radii: [f32; 4]) -> Self {
        let idx = self.len.min(CLIP_MAX - 1);
        self.rects[idx] = (rect, radii);
        self.len = (self.len + 1).min(CLIP_MAX);
        self
    }

    pub(crate) fn coverage(&self, px: f32, py: f32) -> f32 {
        let mut cov = 1.0;
        for &(rect, radii) in &self.rects[..self.len] {
            cov *= round_rect_coverage(px, py, rect, radii);
            if cov <= 0.0 {
                return 0.0;
            }
        }
        cov
    }
}

/// Extend an optional clip with another rounded rect (intersection).
fn clip_with(clip: Option<Clip>, rect: RectF, radii: [f32; 4]) -> Clip {
    clip.map_or_else(|| Clip::single(rect, radii), |c| c.push(rect, radii))
}

/// Signed distance from a point to a rounded rect's edge (negative inside).
/// `radii` are `[top-left, top-right, bottom-right, bottom-left]`.
fn round_rect_sdf(px: f32, py: f32, rect: RectF, radii: [f32; 4]) -> f32 {
    let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    let (hx, hy) = (rect.w * 0.5, rect.h * 0.5);
    let max_r = hx.min(hy).max(0.0);
    let r = match (px < cx, py < cy) {
        (true, true) => radii[0],
        (false, true) => radii[1],
        (false, false) => radii[2],
        (true, false) => radii[3],
    }
    .clamp(0.0, max_r);
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    inside + outside - r
}

/// Anti-aliased coverage of a point inside a rounded rect (1px AA from the SDF).
pub(crate) fn round_rect_coverage(px: f32, py: f32, rect: RectF, radii: [f32; 4]) -> f32 {
    (0.5 - round_rect_sdf(px, py, rect, radii)).clamp(0.0, 1.0)
}

/// Error function, max abs error ~1.5e-7 (Abramowitz & Stegun 7.1.26).
fn erf(x: f32) -> f32 {
    let sign = x.signum();
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let y = 1.0
        - (((((1.061_405_4 * t - 1.453_152) * t) + 1.421_413_7) * t - 0.284_496_74) * t
            + 0.254_829_6)
            * t
            * (-x * x).exp();
    sign * y
}

/// Shadow coverage at signed distance `d` (positive = inside the shadow shape)
/// for a CSS blur radius. The umbra→penumbra falloff is the convolution of a
/// hard edge with a Gaussian of σ = blur/2, i.e. an error-function profile.
/// `blur == 0` is a hard edge.
fn shadow_edge(d: f32, blur: f32) -> f32 {
    let sigma = blur * 0.5;
    if sigma <= 0.0 {
        return if d >= 0.0 { 1.0 } else { 0.0 };
    }
    0.5 * (1.0 + erf(d / (sigma * std::f32::consts::SQRT_2)))
}

/// A 2D affine transform about an origin: forward linear matrix `m = [a,b,c,d]`
/// (maps `(x,y)→(a·x+c·y, b·x+d·y)`), its inverse `inv`, the `origin` in canvas
/// coords, and the source `src` rect (for the dest AABB).
struct Affine {
    m: [f32; 4],
    inv: [f32; 4],
    origin: (f32, f32),
    src: RectF,
}

/// Multiply two 2x2 matrices in `[a,b,c,d]` (column-vector) form.
fn mat_mul(x: [f32; 4], y: [f32; 4]) -> [f32; 4] {
    [
        x[0] * y[0] + x[2] * y[1],
        x[1] * y[0] + x[3] * y[1],
        x[0] * y[2] + x[2] * y[3],
        x[1] * y[2] + x[3] * y[3],
    ]
}

/// The element's paint-time 2D transform (scale/rotate/skew/matrix; `translate`
/// is already baked into layout geometry, so it is skipped here). `None` when
/// there is no transform or only translations. Origin defaults to the box
/// center (the CSS `transform-origin` initial 50% 50%).
fn element_transform(db: &Database, node: NodeId, rect: RectF) -> Option<Affine> {
    use lightningcss::properties::transform::Transform;
    use lightningcss::values::percentage::NumberOrPercentage;
    let list = match db.get_property(
        node,
        &PropertyId::Transform(lightningcss::vendor_prefix::VendorPrefix::None),
    ) {
        Some(Property::Transform(list, _)) => list,
        _ => return None,
    };
    let num = |np: &NumberOrPercentage| match np {
        NumberOrPercentage::Number(n) => *n,
        NumberOrPercentage::Percentage(p) => p.0,
    };
    let mut m = [1.0f32, 0.0, 0.0, 1.0];
    let mut any = false;
    for f in &list.0 {
        let fm = match f {
            Transform::Scale(sx, sy) => [num(sx), 0.0, 0.0, num(sy)],
            Transform::ScaleX(s) => [num(s), 0.0, 0.0, 1.0],
            Transform::ScaleY(s) => [1.0, 0.0, 0.0, num(s)],
            Transform::Rotate(a) | Transform::RotateZ(a) => {
                let r = a.to_degrees().to_radians();
                [r.cos(), r.sin(), -r.sin(), r.cos()]
            }
            Transform::Skew(ax, ay) => [
                1.0,
                ay.to_degrees().to_radians().tan(),
                ax.to_degrees().to_radians().tan(),
                1.0,
            ],
            Transform::SkewX(ax) => [1.0, 0.0, ax.to_degrees().to_radians().tan(), 1.0],
            Transform::SkewY(ay) => [1.0, ay.to_degrees().to_radians().tan(), 0.0, 1.0],
            Transform::Matrix(mat) => [mat.a, mat.b, mat.c, mat.d],
            // translate*/3d/perspective: ignored here (translate is in layout).
            _ => continue,
        };
        m = mat_mul(m, fm);
        any = true;
    }
    if !any {
        return None;
    }
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-6 {
        return None;
    }
    let inv = [m[3] / det, -m[1] / det, -m[2] / det, m[0] / det];
    Some(Affine {
        m,
        inv,
        origin: (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5),
        src: rect,
    })
}

/// The element's `opacity` (clamped 0..1; defaults to 1).
fn element_opacity(db: &Database, node: NodeId) -> f32 {
    match db.get_property(node, &PropertyId::Opacity) {
        Some(Property::Opacity(a)) => a.0.clamp(0.0, 1.0),
        _ => 1.0,
    }
}

/// Paint an element's (outer) box-shadows behind its box. Blur is approximated
/// by a smooth falloff over the blur radius; inset shadows are skipped for now.
fn paint_box_shadows(
    canvas: &mut Canvas,
    db: &Database,
    node: NodeId,
    rect: RectF,
    radii: [f32; 4],
    clip: Option<&Clip>,
    inset: bool,
) {
    let shadows = match db.get_property(
        node,
        &PropertyId::BoxShadow(lightningcss::vendor_prefix::VendorPrefix::None),
    ) {
        Some(Property::BoxShadow(list, _)) => list,
        _ => return,
    };
    let fallback = text_color(db, node);
    // Later shadows paint behind earlier ones, so draw in reverse.
    for sh in shadows.iter().rev() {
        if sh.inset != inset {
            continue;
        }
        let Some(color) = css_rgba(&sh.color, Some(fallback)) else {
            continue;
        };
        if color.3 <= 0.0 {
            continue;
        }
        let ox = sh.x_offset.to_px().unwrap_or(0.0);
        let oy = sh.y_offset.to_px().unwrap_or(0.0);
        let blur = sh.blur.to_px().unwrap_or(0.0).max(0.0);
        let spread = sh.spread.to_px().unwrap_or(0.0);
        if inset {
            paint_inset_shadow(canvas, rect, radii, ox, oy, blur, spread, color, clip);
        } else {
            paint_outer_shadow(canvas, rect, radii, ox, oy, blur, spread, color);
        }
    }
}

/// Outer drop shadow: the box silhouette, offset + spread-grown, blurred, drawn
/// behind the box.
#[allow(clippy::too_many_arguments, reason = "shadow params are intrinsic")]
fn paint_outer_shadow(
    canvas: &mut Canvas,
    rect: RectF,
    radii: [f32; 4],
    ox: f32,
    oy: f32,
    blur: f32,
    spread: f32,
    color: Rgba,
) {
    let srect = RectF {
        x: rect.x + ox - spread,
        y: rect.y + oy - spread,
        w: rect.w + 2.0 * spread,
        h: rect.h + 2.0 * spread,
    };
    if srect.w <= 0.0 || srect.h <= 0.0 {
        return;
    }
    let sradii = [
        (radii[0] + spread).max(0.0),
        (radii[1] + spread).max(0.0),
        (radii[2] + spread).max(0.0),
        (radii[3] + spread).max(0.0),
    ];
    // The Gaussian penumbra reaches ~3σ = 1.5·blur beyond the shape edge.
    let pad = (blur * 1.5).ceil() as i32 + 1;
    let x0 = srect.x.floor() as i32 - pad;
    let y0 = srect.y.floor() as i32 - pad;
    let x1 = (srect.x + srect.w).ceil() as i32 + pad;
    let y1 = (srect.y + srect.h).ceil() as i32 + pad;
    for py in y0..y1 {
        for px in x0..x1 {
            let d = round_rect_sdf(px as f32 + 0.5, py as f32 + 0.5, srect, sradii);
            // Gaussian edge: full inside the shape, fading over the blur radius.
            let cov = shadow_edge(-d, blur);
            if cov <= 0.0 {
                continue;
            }
            canvas.blend(px, py, color.0, color.1, color.2, color.3 * cov);
        }
    }
}

/// Inset shadow: cast inward from the box edges onto its interior, clipped to
/// the box. Strongest at the (offset + spread) inner edge, fading `blur` inward.
#[allow(clippy::too_many_arguments, reason = "shadow params are intrinsic")]
fn paint_inset_shadow(
    canvas: &mut Canvas,
    rect: RectF,
    radii: [f32; 4],
    ox: f32,
    oy: f32,
    blur: f32,
    spread: f32,
    color: Rgba,
    clip: Option<&Clip>,
) {
    // Inner boundary: the box translated by the offset and inset by spread.
    // Pixels of the box that fall *outside* this boundary are in full shadow.
    let irect = RectF {
        x: rect.x + ox + spread,
        y: rect.y + oy + spread,
        w: rect.w - 2.0 * spread,
        h: rect.h - 2.0 * spread,
    };
    let iradii = [
        (radii[0] - spread).max(0.0),
        (radii[1] - spread).max(0.0),
        (radii[2] - spread).max(0.0),
        (radii[3] - spread).max(0.0),
    ];
    let x0 = rect.x.floor() as i32 - 1;
    let y0 = rect.y.floor() as i32 - 1;
    let x1 = (rect.x + rect.w).ceil() as i32 + 1;
    let y1 = (rect.y + rect.h).ceil() as i32 + 1;
    let degenerate = irect.w <= 0.0 || irect.h <= 0.0;
    for py in y0..y1 {
        for px in x0..x1 {
            let (sx, sy) = (px as f32 + 0.5, py as f32 + 0.5);
            // Clip to the box itself (and any ancestor clip).
            let mut box_cov = round_rect_coverage(sx, sy, rect, radii);
            if box_cov <= 0.0 {
                continue;
            }
            if let Some(clip) = clip {
                box_cov *= clip.coverage(sx, sy);
                if box_cov <= 0.0 {
                    continue;
                }
            }
            // SDF to inner boundary: >0 outside (full shadow), <0 inside (fades
            // over the blur radius). A collapsed inner rect = whole box shadowed.
            let cov = if degenerate {
                1.0
            } else {
                shadow_edge(round_rect_sdf(sx, sy, irect, iradii), blur)
            };
            if cov <= 0.0 {
                continue;
            }
            canvas.blend(px, py, color.0, color.1, color.2, color.3 * cov * box_cov);
        }
    }
}

/// Resolve a `LengthPercentage` to px against `base` (px + percentage only).
pub(crate) fn lp_px(lp: &lightningcss::values::length::LengthPercentage, base: f32) -> f32 {
    use lightningcss::values::length::LengthValue;
    use lightningcss::values::percentage::DimensionPercentage;
    match lp {
        DimensionPercentage::Dimension(LengthValue::Px(px)) => *px,
        DimensionPercentage::Percentage(p) => base * p.0,
        _ => 0.0,
    }
}

/// The four corner radii in px (`[tl, tr, br, bl]`), each the horizontal radius,
/// clamped so opposite corners never overlap.
fn corner_radii(db: &Database, node: NodeId, w: f32, h: f32) -> [f32; 4] {
    use lightningcss::vendor_prefix::VendorPrefix as VP;
    let one = |id: PropertyId<'static>| -> f32 {
        match db.get_property(node, &id) {
            Some(Property::BorderTopLeftRadius(s, _))
            | Some(Property::BorderTopRightRadius(s, _))
            | Some(Property::BorderBottomRightRadius(s, _))
            | Some(Property::BorderBottomLeftRadius(s, _)) => lp_px(&s.0, w),
            _ => 0.0,
        }
    };
    let mut r = [
        one(PropertyId::BorderTopLeftRadius(VP::None)),
        one(PropertyId::BorderTopRightRadius(VP::None)),
        one(PropertyId::BorderBottomRightRadius(VP::None)),
        one(PropertyId::BorderBottomLeftRadius(VP::None)),
    ];
    let cap = (w.min(h) * 0.5).max(0.0);
    for v in &mut r {
        *v = v.clamp(0.0, cap);
    }
    let _ = h;
    r
}

/// True if any corner radius is non-zero.
fn has_radius(r: [f32; 4]) -> bool {
    r.iter().any(|&v| v > 0.0)
}

/// Convert a CSS color to `Rgba`, resolving `currentColor` against `current`.
pub(crate) fn css_rgba(color: &CssColor, current: Option<Rgba>) -> Option<Rgba> {
    match color {
        CssColor::RGBA(c) => Some((c.red, c.green, c.blue, c.alpha as f32 / 255.0)),
        CssColor::CurrentColor => current,
        // hsl/hwb, lab/lch, oklab/oklch, color() predefined spaces and the
        // (already-resolved) color-mix() result all convert to sRGB via
        // lightningcss's colorimetry (LAB→XYZ D50→D65→sRGB, OKLab→linear→sRGB).
        _ => color.to_rgb().ok().and_then(|c| match c {
            CssColor::RGBA(c) => Some((c.red, c.green, c.blue, c.alpha as f32 / 255.0)),
            _ => None,
        }),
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

/// Draw a `background-image` raster into the element box honoring
/// `background-size` (cover/contain/lengths/percentages/auto),
/// `background-position`, and `background-repeat` (repeat/repeat-x/repeat-y/
/// no-repeat/space/round on each axis). Clipped to the box (rounded) and any
/// ancestor clip.
fn draw_bg_image(
    canvas: &mut Canvas,
    db: &Database,
    node: NodeId,
    img: &DecodedImage,
    rect: RectF,
    radii: [f32; 4],
    clip: Option<&Clip>,
) {
    use lightningcss::properties::background::BackgroundRepeatKeyword as RK;
    let (iw, ih) = (img.width as f32, img.height as f32);
    if iw <= 0.0 || ih <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }

    // ---- background-size → single tile size (dw, dh) ----
    let (mut dw, mut dh) = bg_tile_size(db, node, iw, ih, rect);
    if dw <= 0.0 || dh <= 0.0 {
        return;
    }

    // ---- background-repeat per axis ----
    let (rx, ry) = bg_repeat(db, node);

    // `round` adjusts the tile size so a whole number fit exactly.
    if matches!(rx, RK::Round) {
        let n = (rect.w / dw).round().max(1.0);
        dw = rect.w / n;
    }
    if matches!(ry, RK::Round) {
        let n = (rect.h / dh).round().max(1.0);
        dh = rect.h / n;
    }

    // ---- background-position → position of the first tile's top-left ----
    let (px_pos, py_pos) = bg_position(db, node, rect, dw, dh);

    // For `space`: tiles pinned to both edges with even gaps; ≥2 copies needed.
    let (start_x, step_x) = axis_layout(rx, rect.x, rect.w, px_pos - rect.x, dw);
    let (start_y, step_y) = axis_layout(ry, rect.y, rect.h, py_pos - rect.y, dh);

    let x0 = rect.x.floor() as i32;
    let y0 = rect.y.floor() as i32;
    let x1 = (rect.x + rect.w).ceil() as i32;
    let y1 = (rect.y + rect.h).ceil() as i32;
    for py in y0..y1 {
        for px in x0..x1 {
            let (sxp, syp) = (px as f32 + 0.5, py as f32 + 0.5);
            // Map to the tile lattice; skip gaps (space/no-repeat).
            let Some(u) = tile_sample(rx, sxp, start_x, step_x, dw, iw) else {
                continue;
            };
            let Some(v) = tile_sample(ry, syp, start_y, step_y, dh, ih) else {
                continue;
            };
            let i = ((v as u32).min(img.height - 1) * img.width + (u as u32).min(img.width - 1))
                as usize
                * 4;
            let mut a = img.rgba[i + 3] as f32 / 255.0;
            a *= round_rect_coverage(sxp, syp, rect, radii);
            if let Some(clip) = clip {
                a *= clip.coverage(sxp, syp);
            }
            if a <= 0.0 {
                continue;
            }
            canvas.blend(px, py, img.rgba[i], img.rgba[i + 1], img.rgba[i + 2], a);
        }
    }
}

/// Resolve `background-size` to a single tile's device size (`dw`, `dh`).
fn bg_tile_size(db: &Database, node: NodeId, iw: f32, ih: f32, rect: RectF) -> (f32, f32) {
    use lightningcss::properties::background::BackgroundSize;
    use lightningcss::values::length::LengthPercentageOrAuto as LPA;
    let size = match db.get_property(node, &PropertyId::BackgroundSize) {
        Some(Property::BackgroundSize(list)) => list.first().cloned(),
        _ => None,
    };
    match size {
        Some(BackgroundSize::Cover) => {
            let s = (rect.w / iw).max(rect.h / ih);
            (iw * s, ih * s)
        }
        Some(BackgroundSize::Contain) => {
            let s = (rect.w / iw).min(rect.h / ih);
            (iw * s, ih * s)
        }
        Some(BackgroundSize::Explicit { width, height }) => {
            let w = match &width {
                LPA::Auto => None,
                LPA::LengthPercentage(lp) => Some(lp_px(lp, rect.w)),
            };
            let h = match &height {
                LPA::Auto => None,
                LPA::LengthPercentage(lp) => Some(lp_px(lp, rect.h)),
            };
            match (w, h) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => (w, w / iw * ih),
                (None, Some(h)) => (h / ih * iw, h),
                (None, None) => (iw, ih),
            }
        }
        None => (iw, ih),
    }
}

/// The `background-repeat` keyword for each axis (defaults to repeat/repeat).
fn bg_repeat(
    db: &Database,
    node: NodeId,
) -> (
    lightningcss::properties::background::BackgroundRepeatKeyword,
    lightningcss::properties::background::BackgroundRepeatKeyword,
) {
    use lightningcss::properties::background::BackgroundRepeatKeyword as RK;
    match db.get_property(node, &PropertyId::BackgroundRepeat) {
        Some(Property::BackgroundRepeat(list)) => match list.first() {
            Some(r) => (r.x, r.y),
            None => (RK::Repeat, RK::Repeat),
        },
        _ => (RK::Repeat, RK::Repeat),
    }
}

/// Resolve `background-position` to the first tile's device top-left corner.
/// A percentage `p` aligns the image's `p` point to the box's `p` point.
fn bg_position(db: &Database, node: NodeId, rect: RectF, dw: f32, dh: f32) -> (f32, f32) {
    use lightningcss::values::position::PositionComponent as PC;
    let (mut fx, mut fy) = (0.0f32, 0.0f32);
    if let Some(Property::BackgroundPosition(list)) =
        db.get_property(node, &PropertyId::BackgroundPosition)
    {
        if let Some(bp) = list.first() {
            let p: lightningcss::values::position::Position = bp.into();
            fx = resolve_pos_axis(&p.x, rect.w, dw);
            fy = resolve_pos_axis(&p.y, rect.h, dh);
            let _ = (PC::Center::<()>,);
        }
    }
    (rect.x + fx, rect.y + fy)
}

/// One axis of background-position: the offset of the tile's top-left within the
/// box, where percentages align matching points (`(box - tile) * p`).
fn resolve_pos_axis<S: lightningcss::traits::ToCss>(
    pc: &lightningcss::values::position::PositionComponent<S>,
    box_len: f32,
    tile: f32,
) -> f32 {
    use lightningcss::values::position::PositionComponent as PC;
    match pc {
        PC::Center => (box_len - tile) * 0.5,
        PC::Length(lp) => match lp {
            lightningcss::values::length::LengthPercentage::Percentage(p) => {
                (box_len - tile) * p.0
            }
            other => lp_px(other, box_len),
        },
        PC::Side { side, offset } => {
            let s = {
                let mut buf = String::new();
                let mut pr = lightningcss::printer::Printer::new(
                    &mut buf,
                    lightningcss::stylesheet::PrinterOptions::default(),
                );
                let _ = side.to_css(&mut pr);
                buf
            };
            let off = offset
                .as_ref()
                .map(|l| lp_px(l, box_len))
                .unwrap_or(0.0);
            if s.eq_ignore_ascii_case("right") || s.eq_ignore_ascii_case("bottom") {
                box_len - tile - off
            } else {
                off
            }
        }
    }
}

/// For one axis, compute `(start, step)` such that tiles are drawn at
/// `start + k*step`. For `space` with ≥2 tiles, pin to both edges with even
/// gaps; otherwise `step == tile`.
fn axis_layout(
    rk: lightningcss::properties::background::BackgroundRepeatKeyword,
    origin: f32,
    box_len: f32,
    offset: f32,
    tile: f32,
) -> (f32, f32) {
    use lightningcss::properties::background::BackgroundRepeatKeyword as RK;
    match rk {
        RK::Space => {
            let n = (box_len / tile).floor().max(1.0);
            if n <= 1.0 {
                (origin + offset, tile)
            } else {
                let gap = (box_len - n * tile) / (n - 1.0);
                (origin, tile + gap)
            }
        }
        _ => (origin + offset, tile),
    }
}

/// Sample coordinate within the source image for a device coordinate, honoring
/// the repeat mode. Returns `None` where nothing is painted (gaps / outside a
/// non-repeated tile).
fn tile_sample(
    rk: lightningcss::properties::background::BackgroundRepeatKeyword,
    coord: f32,
    start: f32,
    step: f32,
    tile: f32,
    img_len: f32,
) -> Option<f32> {
    use lightningcss::properties::background::BackgroundRepeatKeyword as RK;
    let rel = coord - start;
    match rk {
        RK::NoRepeat => {
            if rel < 0.0 || rel >= tile {
                None
            } else {
                Some(rel / tile * img_len)
            }
        }
        RK::Space => {
            if rel < 0.0 {
                return None;
            }
            let k = (rel / step).floor();
            let within = rel - k * step;
            if within >= tile {
                None // in the gap
            } else {
                Some(within / tile * img_len)
            }
        }
        // Repeat and Round both tile continuously.
        _ => {
            let m = rel.rem_euclid(step);
            Some(m / tile * img_len)
        }
    }
}

/// The element's first `background-image` gradient, if any.
fn background_gradient(
    db: &Database,
    node: NodeId,
) -> Option<lightningcss::values::gradient::Gradient> {
    use lightningcss::values::image::Image;
    match db.get_property(node, &PropertyId::BackgroundImage) {
        Some(Property::BackgroundImage(list)) => list.iter().find_map(|img| match img {
            Image::Gradient(g) => Some((**g).clone()),
            _ => None,
        }),
        _ => None,
    }
}

/// The CSS angle (degrees, 0 = to top) of a linear-gradient direction.
fn linear_angle_deg(dir: &lightningcss::values::gradient::LineDirection) -> f32 {
    use lightningcss::values::gradient::LineDirection as D;
    use lightningcss::values::position::{
        HorizontalPositionKeyword as HK, VerticalPositionKeyword as VK,
    };
    match dir {
        D::Angle(a) => a.to_degrees(),
        D::Horizontal(HK::Left) => 270.0,
        D::Horizontal(HK::Right) => 90.0,
        D::Vertical(VK::Top) => 0.0,
        D::Vertical(VK::Bottom) => 180.0,
        D::Corner {
            horizontal,
            vertical,
        } => match (matches!(horizontal, HK::Right), matches!(vertical, VK::Top)) {
            (true, true) => 45.0,
            (true, false) => 135.0,
            (false, false) => 225.0,
            (false, true) => 315.0,
        },
    }
}

/// A color stop's position as a fraction of the gradient line length `len`.
fn stop_fraction(lp: &lightningcss::values::length::LengthPercentage, len: f32) -> f32 {
    use lightningcss::values::length::LengthValue;
    use lightningcss::values::percentage::DimensionPercentage;
    match lp {
        DimensionPercentage::Percentage(p) => p.0,
        DimensionPercentage::Dimension(LengthValue::Px(px)) if len > 0.0 => px / len,
        _ => 0.0,
    }
}

/// Resolve gradient items to `(position 0..1, color)` stops: missing positions
/// are spread evenly (first→0, last→1) and clamped monotonic. Hints are ignored.
fn resolve_stops(
    items: &[lightningcss::values::gradient::GradientItem<
        lightningcss::values::length::LengthPercentage,
    >],
    len: f32,
) -> Vec<(f32, Rgba)> {
    use lightningcss::values::gradient::GradientItem;
    let stops: Vec<(Option<f32>, Rgba)> = items
        .iter()
        .filter_map(|item| match item {
            GradientItem::ColorStop(cs) => {
                let color = css_rgba(&cs.color, Some((0, 0, 0, 1.0))).unwrap_or((0, 0, 0, 1.0));
                Some((cs.position.as_ref().map(|p| stop_fraction(p, len)), color))
            }
            GradientItem::Hint(_) => None,
        })
        .collect();
    spread_stops(stops)
}

/// Resolve conic-gradient items (angle/percentage positions) to `(0..1, color)`
/// stops, fraction-of-a-turn. Mirrors [`resolve_stops`] but for angular stops.
fn resolve_angle_stops(
    items: &[lightningcss::values::gradient::GradientItem<
        lightningcss::values::angle::AnglePercentage,
    >],
) -> Vec<(f32, Rgba)> {
    use lightningcss::values::gradient::GradientItem;
    use lightningcss::values::percentage::DimensionPercentage;
    let stops: Vec<(Option<f32>, Rgba)> = items
        .iter()
        .filter_map(|item| match item {
            GradientItem::ColorStop(cs) => {
                let color = css_rgba(&cs.color, Some((0, 0, 0, 1.0))).unwrap_or((0, 0, 0, 1.0));
                let frac = cs.position.as_ref().map(|p| match p {
                    DimensionPercentage::Percentage(pct) => pct.0,
                    DimensionPercentage::Dimension(a) => a.to_degrees() / 360.0,
                    _ => 0.0,
                });
                Some((frac, color))
            }
            GradientItem::Hint(_) => None,
        })
        .collect();
    spread_stops(stops)
}

/// Fill in missing stop positions: ends default to 0/1, interior gaps are spread
/// evenly, and positions are clamped monotonic non-decreasing.
fn spread_stops(mut stops: Vec<(Option<f32>, Rgba)>) -> Vec<(f32, Rgba)> {
    let n = stops.len();
    if n == 0 {
        return Vec::new();
    }
    if stops[0].0.is_none() {
        stops[0].0 = Some(0.0);
    }
    if stops[n - 1].0.is_none() {
        stops[n - 1].0 = Some(1.0);
    }
    let mut i = 0;
    while i < n {
        if stops[i].0.is_some() {
            i += 1;
            continue;
        }
        let start = stops[i - 1].0.unwrap_or(0.0);
        let mut j = i;
        while j < n && stops[j].0.is_none() {
            j += 1;
        }
        let end = stops[j].0.unwrap_or(1.0);
        let span = j - i + 1;
        for k in i..j {
            let frac = (k - i + 1) as f32 / span as f32;
            stops[k].0 = Some(start + (end - start) * frac);
        }
        i = j;
    }
    let mut prev = 0.0;
    stops
        .into_iter()
        .map(|(p, c)| {
            let v = p.unwrap_or(0.0).max(prev);
            prev = v;
            (v, c)
        })
        .collect()
}

/// Linear interpolate two colors (sRGB, not gamma-correct — adequate for v1).
fn lerp_rgba(a: Rgba, b: Rgba, f: f32) -> Rgba {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * f).round() as u8;
    (l(a.0, b.0), l(a.1, b.1), l(a.2, b.2), a.3 + (b.3 - a.3) * f)
}

/// Sample a stop list at `t` (0..1).
fn gradient_color_at(stops: &[(f32, Rgba)], t: f32) -> Rgba {
    if stops.is_empty() {
        return (0, 0, 0, 0.0);
    }
    if t <= stops[0].0 {
        return stops[0].1;
    }
    let last = stops[stops.len() - 1];
    if t >= last.0 {
        return last.1;
    }
    for w in stops.windows(2) {
        let (p0, c0) = w[0];
        let (p1, c1) = w[1];
        if t >= p0 && t <= p1 {
            let f = if p1 > p0 { (t - p0) / (p1 - p0) } else { 0.0 };
            return lerp_rgba(c0, c1, f);
        }
    }
    last.1
}

/// Fill a rounded rect with a radial gradient (circle, from the box center,
/// farthest-corner radius — the common case; explicit shape/size/position are
/// not parsed yet). Clipped to the rounded box.
fn fill_radial_gradient(
    canvas: &mut Canvas,
    rect: RectF,
    radii: [f32; 4],
    rg: &lightningcss::values::gradient::RadialGradient,
    clip: Option<&Clip>,
) {
    // Center: resolve the gradient position within the box (default center).
    let cx = rect.x + position_px(&rg.position.x, rect.w);
    let cy = rect.y + position_px(&rg.position.y, rect.h);

    // Per-axis distances from the center to the box's near/far sides.
    let dx_far = (cx - rect.x).max(rect.x + rect.w - cx).max(0.0);
    let dy_far = (cy - rect.y).max(rect.y + rect.h - cy).max(0.0);
    let dx_close = (cx - rect.x).min(rect.x + rect.w - cx).max(0.0);
    let dy_close = (cy - rect.y).min(rect.y + rect.h - cy).max(0.0);

    let (rx, ry) = radial_radii(&rg.shape, [dx_close, dy_close, dx_far, dy_far]);
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    // Stops are positioned along the gradient ray (length = rx for sampling).
    let stops = resolve_stops(&rg.items, rx);
    if stops.is_empty() {
        return;
    }
    let x0 = rect.x.floor() as i32 - 1;
    let y0 = rect.y.floor() as i32 - 1;
    let x1 = (rect.x + rect.w).ceil() as i32 + 1;
    let y1 = (rect.y + rect.h).ceil() as i32 + 1;
    for py in y0..y1 {
        for px in x0..x1 {
            let (sx, sy) = (px as f32 + 0.5, py as f32 + 0.5);
            let mut cov = round_rect_coverage(sx, sy, rect, radii);
            if cov <= 0.0 {
                continue;
            }
            if let Some(clip) = clip {
                cov *= clip.coverage(sx, sy);
                if cov <= 0.0 {
                    continue;
                }
            }
            // Normalized elliptical distance: 1.0 on the ellipse boundary.
            let nx = (sx - cx) / rx;
            let ny = (sy - cy) / ry;
            let t = (nx * nx + ny * ny).sqrt().clamp(0.0, 1.0);
            let c = gradient_color_at(&stops, t);
            canvas.blend(px, py, c.0, c.1, c.2, c.3 * cov);
        }
    }
}

/// Resolve a radial gradient's `(rx, ry)` from its ending shape and the box's
/// `[dx_close, dy_close, dx_far, dy_far]` side distances. Default shape is an
/// ellipse sized to `farthest-corner` (CSS Images §3.4).
fn radial_radii(shape: &lightningcss::values::gradient::EndingShape, d: [f32; 4]) -> (f32, f32) {
    use lightningcss::values::gradient::{Circle, EndingShape, Ellipse, ShapeExtent};
    use lightningcss::values::length::{Length, LengthValue};
    let [dxc, dyc, dxf, dyf] = d;
    // sqrt(2): a corner-extent ellipse keeps the side-ellipse aspect ratio while
    // passing through the corner, which scales both radii by exactly √2.
    const SQRT2: f32 = std::f32::consts::SQRT_2;
    match shape {
        EndingShape::Circle(Circle::Radius(Length::Value(LengthValue::Px(r)))) => (*r, *r),
        EndingShape::Circle(Circle::Extent(ext)) => {
            let r = match ext {
                ShapeExtent::ClosestSide => dxc.min(dyc),
                ShapeExtent::FarthestSide => dxf.max(dyf),
                ShapeExtent::ClosestCorner => (dxc * dxc + dyc * dyc).sqrt(),
                ShapeExtent::FarthestCorner => (dxf * dxf + dyf * dyf).sqrt(),
            };
            (r, r)
        }
        EndingShape::Circle(Circle::Radius(_)) => {
            let r = (dxf * dxf + dyf * dyf).sqrt();
            (r, r)
        }
        EndingShape::Ellipse(Ellipse::Size { x, y }) => {
            // x/y are LengthPercentage against the box's width/height extents.
            (lp_px(x, dxf * 2.0), lp_px(y, dyf * 2.0))
        }
        EndingShape::Ellipse(Ellipse::Extent(ext)) => match ext {
            ShapeExtent::ClosestSide => (dxc, dyc),
            ShapeExtent::FarthestSide => (dxf, dyf),
            ShapeExtent::ClosestCorner => (dxc * SQRT2, dyc * SQRT2),
            ShapeExtent::FarthestCorner => (dxf * SQRT2, dyf * SQRT2),
        },
    }
}

/// Resolve a gradient/background position component to pixels within an extent
/// (`center` → half; `Length`/percentage from the start edge; side keyword with
/// optional offset). Unknown forms fall back to the center.
fn position_px<S>(
    comp: &lightningcss::values::position::PositionComponent<S>,
    extent: f32,
) -> f32 {
    use lightningcss::values::position::PositionComponent;
    match comp {
        PositionComponent::Center => extent * 0.5,
        PositionComponent::Length(lp) => lp_px(lp, extent),
        // `Side { side, offset }`: we don't know which physical side `S` is, so
        // approximate from the offset measured from the start edge (covers the
        // common `left/top <offset>` case; bare side keywords → start edge).
        PositionComponent::Side { offset, .. } => offset.as_ref().map_or(0.0, |o| lp_px(o, extent)),
    }
}

/// Fill a rounded rect with a conic gradient (clipped). Color sweeps clockwise
/// from `angle` (0deg = up), one full turn; explicit position sets the center.
fn fill_conic_gradient(
    canvas: &mut Canvas,
    rect: RectF,
    radii: [f32; 4],
    cg: &lightningcss::values::gradient::ConicGradient,
    clip: Option<&Clip>,
) {
    let stops = resolve_angle_stops(&cg.items);
    if stops.is_empty() {
        return;
    }
    let cx = rect.x + position_px(&cg.position.x, rect.w);
    let cy = rect.y + position_px(&cg.position.y, rect.h);
    let start = cg.angle.to_degrees();
    let x0 = rect.x.floor() as i32 - 1;
    let y0 = rect.y.floor() as i32 - 1;
    let x1 = (rect.x + rect.w).ceil() as i32 + 1;
    let y1 = (rect.y + rect.h).ceil() as i32 + 1;
    for py in y0..y1 {
        for px in x0..x1 {
            let (sx, sy) = (px as f32 + 0.5, py as f32 + 0.5);
            let mut cov = round_rect_coverage(sx, sy, rect, radii);
            if cov <= 0.0 {
                continue;
            }
            if let Some(clip) = clip {
                cov *= clip.coverage(sx, sy);
                if cov <= 0.0 {
                    continue;
                }
            }
            // Angle clockwise from straight up (CSS conic convention).
            let deg = (sx - cx).atan2(cy - sy).to_degrees();
            let frac = (((deg - start) % 360.0) + 360.0) % 360.0 / 360.0;
            let c = gradient_color_at(&stops, frac);
            canvas.blend(px, py, c.0, c.1, c.2, c.3 * cov);
        }
    }
}

/// Fill a rounded rect with a linear gradient (clipped). Repeating gradients are
/// clamped to a single pass.
fn fill_linear_gradient(
    canvas: &mut Canvas,
    rect: RectF,
    radii: [f32; 4],
    lg: &lightningcss::values::gradient::LinearGradient,
    clip: Option<&Clip>,
) {
    let rad = linear_angle_deg(&lg.direction).to_radians();
    let (dx, dy) = (rad.sin(), -rad.cos());
    let len = (rect.w * dx).abs() + (rect.h * dy).abs();
    if len <= 0.0 {
        return;
    }
    let stops = resolve_stops(&lg.items, len);
    if stops.is_empty() {
        return;
    }
    let (cx, cy) = (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5);
    let x0 = rect.x.floor() as i32 - 1;
    let y0 = rect.y.floor() as i32 - 1;
    let x1 = (rect.x + rect.w).ceil() as i32 + 1;
    let y1 = (rect.y + rect.h).ceil() as i32 + 1;
    for py in y0..y1 {
        for px in x0..x1 {
            let (sx, sy) = (px as f32 + 0.5, py as f32 + 0.5);
            let mut cov = round_rect_coverage(sx, sy, rect, radii);
            if cov <= 0.0 {
                continue;
            }
            if let Some(clip) = clip {
                cov *= clip.coverage(sx, sy);
                if cov <= 0.0 {
                    continue;
                }
            }
            let t = (((sx - cx) * dx + (sy - cy) * dy) / len + 0.5).clamp(0.0, 1.0);
            let c = gradient_color_at(&stops, t);
            canvas.blend(px, py, c.0, c.1, c.2, c.3 * cov);
        }
    }
}

/// A border side's used width, visibility, and color.
fn border_side(
    db: &Database,
    layout: &LayoutState,
    node: NodeId,
    width_id: PropertyId<'static>,
    style_id: PropertyId<'static>,
    color_id: PropertyId<'static>,
    fallback: Rgba,
) -> Option<(f32, Rgba)> {
    let width = layout
        .get_property(node, &width_id)
        .map_or(0.0, Subpixel::to_f32);
    if width <= 0.0 {
        return None;
    }
    let visible = matches!(
        db.get_property(node, &style_id),
        Some(Property::BorderTopStyle(s))
            | Some(Property::BorderBottomStyle(s))
            | Some(Property::BorderLeftStyle(s))
            | Some(Property::BorderRightStyle(s))
            if !matches!(s, LineStyle::None | LineStyle::Hidden)
    );
    if !visible {
        return None;
    }
    let color = match db.get_property(node, &color_id) {
        Some(Property::BorderTopColor(c))
        | Some(Property::BorderBottomColor(c))
        | Some(Property::BorderLeftColor(c))
        | Some(Property::BorderRightColor(c)) => css_rgba(&c, Some(fallback)).unwrap_or(fallback),
        _ => fallback,
    };
    Some((width, color))
}

/// Paint an element's borders. Square borders with no clip take the fast
/// per-side rect path (honoring per-side colors); rounded or clipped borders are
/// drawn as a single anti-aliased ring (outer minus inner rounded rect) in the
/// first present side's color (the common uniform case).
fn paint_borders(
    canvas: &mut Canvas,
    db: &Database,
    layout: &LayoutState,
    node: NodeId,
    rect: RectF,
    radii: [f32; 4],
    clip: Option<&Clip>,
) {
    use lightningcss::properties::PropertyId as P;
    let fb = text_color(db, node);
    let top = border_side(
        db,
        layout,
        node,
        P::BorderTopWidth,
        P::BorderTopStyle,
        P::BorderTopColor,
        fb,
    );
    let bottom = border_side(
        db,
        layout,
        node,
        P::BorderBottomWidth,
        P::BorderBottomStyle,
        P::BorderBottomColor,
        fb,
    );
    let left = border_side(
        db,
        layout,
        node,
        P::BorderLeftWidth,
        P::BorderLeftStyle,
        P::BorderLeftColor,
        fb,
    );
    let right = border_side(
        db,
        layout,
        node,
        P::BorderRightWidth,
        P::BorderRightStyle,
        P::BorderRightColor,
        fb,
    );
    if top.is_none() && bottom.is_none() && left.is_none() && right.is_none() {
        return;
    }
    let RectF { x, y, w, h } = rect;

    if !has_radius(radii) && clip.is_none() {
        if let Some((tw, c)) = top {
            canvas.fill_rect(x, y, w, tw, c);
        }
        if let Some((bw, c)) = bottom {
            canvas.fill_rect(x, y + h - bw, w, bw, c);
        }
        if let Some((lw, c)) = left {
            canvas.fill_rect(x, y, lw, h, c);
        }
        if let Some((rw, c)) = right {
            canvas.fill_rect(x + w - rw, y, rw, h, c);
        }
        return;
    }

    // Rounded / clipped: ring between the outer and inner rounded rects.
    let tw = top.map_or(0.0, |s| s.0);
    let bw = bottom.map_or(0.0, |s| s.0);
    let lw = left.map_or(0.0, |s| s.0);
    let rw = right.map_or(0.0, |s| s.0);
    let color = top.or(right).or(bottom).or(left).map_or(fb, |s| s.1);
    let inner = RectF {
        x: x + lw,
        y: y + tw,
        w: (w - lw - rw).max(0.0),
        h: (h - tw - bw).max(0.0),
    };
    let inner_radii = [
        (radii[0] - lw.max(tw)).max(0.0),
        (radii[1] - rw.max(tw)).max(0.0),
        (radii[2] - rw.max(bw)).max(0.0),
        (radii[3] - lw.max(bw)).max(0.0),
    ];
    let x0 = x.floor() as i32 - 1;
    let y0 = y.floor() as i32 - 1;
    let x1 = (x + w).ceil() as i32 + 1;
    let y1 = (y + h).ceil() as i32 + 1;
    for py in y0..y1 {
        for px in x0..x1 {
            let (sx, sy) = (px as f32 + 0.5, py as f32 + 0.5);
            let outer = round_rect_coverage(sx, sy, rect, radii);
            let inner_cov = round_rect_coverage(sx, sy, inner, inner_radii);
            let mut ring = (outer - inner_cov).max(0.0);
            if ring <= 0.0 {
                continue;
            }
            if let Some(clip) = clip {
                ring *= clip.coverage(sx, sy);
            }
            canvas.blend(px, py, color.0, color.1, color.2, color.3 * ring);
        }
    }
}

/// Children of `node` in DOM (paint) order. `DomTree::children` yields reverse
/// DOM order, so reverse it back.
fn children_in_order(tree: &DomTree, node: NodeId) -> Vec<NodeId> {
    let mut kids: Vec<NodeId> = tree.children(node).collect();
    kids.reverse();
    kids
}

/// Whether the node is positioned (`position` other than `static`).
fn is_positioned(db: &Database, node: NodeId) -> bool {
    use lightningcss::properties::position::Position;
    matches!(
        db.get_property(node, &PropertyId::Position),
        Some(Property::Position(p)) if !matches!(p, Position::Static)
    )
}

/// The node's `z-index` (treating `auto` as 0 for the within-context ordering).
fn z_index(db: &Database, node: NodeId) -> i32 {
    use lightningcss::properties::position::ZIndex;
    match db.get_property(node, &PropertyId::ZIndex) {
        Some(Property::ZIndex(ZIndex::Integer(z))) => z,
        _ => 0,
    }
}

/// Paint `node`'s children in CSS stacking order (a flattened approximation):
/// negative-`z-index` positioned boxes, then in-flow content in DOM order, then
/// non-negative positioned boxes ordered by `z-index` (stable on DOM order).
/// Each positioned subtree is its own context, so this covers the common
/// overlap cases (modals, dropdowns, sticky bars) without a full z-tree.
fn paint_children_stacked(node: NodeId, ctx: &mut Ctx<'_>, canvas: &mut Canvas) {
    let kids = children_in_order(ctx.tree, node);
    let mut below: Vec<(i32, usize, NodeId)> = Vec::new();
    let mut normal: Vec<NodeId> = Vec::new();
    let mut above: Vec<(i32, usize, NodeId)> = Vec::new();
    for (i, &c) in kids.iter().enumerate() {
        if is_positioned(&ctx.db, c) {
            let z = z_index(&ctx.db, c);
            if z < 0 { &mut below } else { &mut above }.push((z, i, c));
        } else {
            normal.push(c);
        }
    }
    below.sort_by_key(|(z, i, _)| (*z, *i));
    above.sort_by_key(|(z, i, _)| (*z, *i));
    for (_, _, c) in below {
        paint_node(c, ctx, canvas);
    }
    for c in normal {
        paint_node(c, ctx, canvas);
    }
    for (_, _, c) in above {
        paint_node(c, ctx, canvas);
    }
}

/// Context threaded through the recursive paint walk.
struct Ctx<'a> {
    tree: &'a DomTree,
    styler: Arc<Styler>,
    db: Arc<Database>,
    layout: &'a LayoutState,
    images: &'a ImageStore,
    bg_images: &'a ImageStore,
    vw: u32,
    vh: u32,
    swash: SwashCache,
    /// Active clip (from an `overflow != visible` ancestor), if any.
    clip: Option<Clip>,
}

/// Paint a laid-out page into a fresh [`Canvas`]. `images` supplies decoded
/// `<img>` rasters and `bg_images` decoded `background-image: url()` rasters
/// (both keyed by element); pass empty maps to skip them.
#[allow(clippy::too_many_arguments)]
pub fn paint_page(
    tree: &DomTree,
    styler: Arc<Styler>,
    db: Arc<Database>,
    layout: &LayoutState,
    images: &ImageStore,
    bg_images: &ImageStore,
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
        bg_images,
        vw,
        vh,
        swash: SwashCache::new(),
        clip: None,
    };
    paint_node(NodeId(0), &mut ctx, &mut canvas);
    canvas
}

/// Whether `overflow` (x or y) clips descendants (anything other than `visible`).
fn clips_overflow(db: &Database, node: NodeId) -> bool {
    use lightningcss::properties::overflow::OverflowKeyword;
    matches!(
        db.get_property(node, &PropertyId::OverflowX),
        Some(Property::OverflowX(k)) if !matches!(k, OverflowKeyword::Visible)
    ) || matches!(
        db.get_property(node, &PropertyId::OverflowY),
        Some(Property::OverflowY(k)) if !matches!(k, OverflowKeyword::Visible)
    )
}

/// Blit `img` scaled (nearest-neighbor) into the device rect `(x, y, w, h)`,
/// optionally clipped (e.g. to a rounded box or an `overflow` ancestor).
fn blit_image(
    canvas: &mut Canvas,
    img: &DecodedImage,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    clip: Option<&Clip>,
) {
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
            let mut alpha = a as f32 / 255.0;
            if let Some(clip) = clip {
                alpha *= clip.coverage((x0 + dx) as f32 + 0.5, (y0 + dy) as f32 + 0.5);
                if alpha <= 0.0 {
                    continue;
                }
            }
            canvas.blend(x0 + dx, y0 + dy, r, g, b, alpha);
        }
    }
}

fn paint_node(node: NodeId, ctx: &mut Ctx<'_>, canvas: &mut Canvas) {
    match ctx.tree.get_node(node) {
        Some(NodeData::Element { .. }) => {
            // `opacity < 1` and a 2D `transform` both isolate the element +
            // subtree into a layer, then composite it (faded, and/or through the
            // affine transform about the box center).
            let opacity = element_opacity(&ctx.db, node);
            let rectf = {
                let b = ctx.layout.get_node(node);
                match (b.x, b.y, b.width, b.height) {
                    (Some(x), Some(y), Some(w), Some(h)) => Some(RectF {
                        x: x.to_f32(),
                        y: y.to_f32(),
                        w: w.to_f32(),
                        h: h.to_f32(),
                    }),
                    _ => None,
                }
            };
            let transform = rectf.and_then(|r| element_transform(&ctx.db, node, r));
            let filters = filter::filter_list(&ctx.db, node);
            let backdrop = filter::backdrop_filter_list(&ctx.db, node);
            let blend_mode = blend::mix_blend_mode(&ctx.db, node);
            let clip_shape = rectf.and_then(|r| clip_path::resolve(&ctx.db, node, r));

            let isolate = opacity < 1.0
                || transform.is_some()
                || filters.is_some()
                || blend_mode.is_some()
                || clip_shape.is_some();

            if isolate {
                // `backdrop-filter` samples the already-painted backdrop within
                // the element box and blurs it before the element paints.
                if let (Some(bf), Some(r)) = (backdrop.as_ref(), rectf) {
                    apply_backdrop_filter(canvas, r, bf);
                }
                let mut layer = Canvas::transparent(canvas.width, canvas.height);
                paint_element(node, ctx, &mut layer);
                if let Some(fs) = &filters {
                    filter::apply_filters(&mut layer, fs);
                }
                if let Some(shape) = &clip_shape {
                    clip_path::apply_clip(&mut layer, shape);
                }
                match (blend_mode, transform) {
                    (Some(mode), _) => blend::composite_blend(canvas, &layer, mode, opacity),
                    (None, Some(t)) => canvas.composite_transformed(&layer, &t, opacity),
                    (None, None) => canvas.composite(&layer, opacity),
                }
            } else {
                // A lone `backdrop-filter` still blurs the backdrop.
                if let (Some(bf), Some(r)) = (backdrop.as_ref(), rectf) {
                    apply_backdrop_filter(canvas, r, bf);
                }
                paint_element(node, ctx, canvas);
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

/// Best-effort `backdrop-filter`: copy the current canvas into a scratch layer,
/// filter it, then write the filtered result back only inside the element's box.
fn apply_backdrop_filter(
    canvas: &mut Canvas,
    rect: RectF,
    filters: &[lightningcss::properties::effects::Filter<'_>],
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    // Filter a full-frame copy (blur needs neighborhood beyond the box), then
    // blit the box region back. Opaque backdrop → alpha stays 255.
    let mut layer = Canvas::transparent(canvas.width, canvas.height);
    layer.data.copy_from_slice(&canvas.data);
    filter::apply_filters(&mut layer, filters);
    let x0 = rect.x.floor().max(0.0) as i32;
    let y0 = rect.y.floor().max(0.0) as i32;
    let x1 = ((rect.x + rect.w).ceil() as i32).min(canvas.width as i32);
    let y1 = ((rect.y + rect.h).ceil() as i32).min(canvas.height as i32);
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y as usize) * (canvas.width as usize) + (x as usize)) * 4;
            canvas.data[i..i + 4].copy_from_slice(&layer.data[i..i + 4]);
        }
    }
}

/// Paint an element's box (shadows, background, gradient, image, borders) and
/// then its children.
fn paint_element(node: NodeId, ctx: &mut Ctx<'_>, canvas: &mut Canvas) {
    let mut child_clip = ctx.clip;
    if let (Some(x), Some(y), Some(w), Some(h)) = {
        let b = ctx.layout.get_node(node);
        (b.x, b.y, b.width, b.height)
    } {
        let rect = RectF {
            x: x.to_f32(),
            y: y.to_f32(),
            w: w.to_f32(),
            h: h.to_f32(),
        };
        let radii = corner_radii(&ctx.db, node, rect.w, rect.h);
        let clip = ctx.clip;

        // Outer drop shadows paint behind the box.
        paint_box_shadows(canvas, &ctx.db, node, rect, radii, clip.as_ref(), false);

        // Background fill (rounded + clipped when needed).
        if let Some(bg) = background_color(&ctx.db, node) {
            if has_radius(radii) || clip.is_some() {
                canvas.fill_round_rect(rect, radii, bg, clip.as_ref());
            } else {
                canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
            }
        }
        // Background raster image (paints over the background color).
        if let Some(img) = ctx.bg_images.get(&node) {
            draw_bg_image(canvas, &ctx.db, node, img, rect, radii, clip.as_ref());
        }
        // Background gradient (paints over the background color).
        if let Some(grad) = background_gradient(&ctx.db, node) {
            use lightningcss::values::gradient::Gradient;
            match &grad {
                Gradient::Linear(lg) | Gradient::RepeatingLinear(lg) => {
                    fill_linear_gradient(canvas, rect, radii, lg, clip.as_ref());
                }
                Gradient::Radial(rg) | Gradient::RepeatingRadial(rg) => {
                    fill_radial_gradient(canvas, rect, radii, rg, clip.as_ref());
                }
                Gradient::Conic(cg) | Gradient::RepeatingConic(cg) => {
                    fill_conic_gradient(canvas, rect, radii, cg, clip.as_ref());
                }
                _ => {}
            }
        }
        // Inset shadows paint over the background, inside the box.
        paint_box_shadows(canvas, &ctx.db, node, rect, radii, clip.as_ref(), true);
        // Replaced content (clipped to the box's rounded rect + ancestor).
        if let Some(img) = ctx.images.get(&node) {
            let img_clip = if has_radius(radii) {
                Some(clip_with(clip, rect, radii))
            } else {
                clip
            };
            blit_image(
                canvas,
                img,
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                img_clip.as_ref(),
            );
        }
        paint_borders(
            canvas,
            &ctx.db,
            ctx.layout,
            node,
            rect,
            radii,
            clip.as_ref(),
        );

        // An `overflow != visible` box clips its descendants to its box,
        // intersected with any ancestor clips already in effect.
        if clips_overflow(&ctx.db, node) {
            child_clip = Some(clip_with(ctx.clip, rect, radii));
        }
    }
    let saved = ctx.clip;
    ctx.clip = child_clip;
    paint_children_stacked(node, ctx, canvas);
    ctx.clip = saved;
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

    // `text-overflow: ellipsis` on the nearest block ancestor that clips: if the
    // (single-line, unwrapped) run overflows the box, truncate + append U+2026.
    let ellipsis_box = text_overflow_ellipsis_box(ctx, node, ox);
    let mut buffer = Buffer::new(&mut fs, Metrics::new(font_size, line_height));
    if let Some(avail) = ellipsis_box {
        // Shape unwrapped to measure, then truncate to fit `avail`.
        buffer.set_size(&mut fs, None, None);
        buffer.set_text(&mut fs, text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fs, false);
        let full = line_run_width(&buffer);
        if full > avail {
            let truncated = truncate_to_width(&mut fs, &attrs, text, avail, font_size, line_height);
            buffer.set_text(&mut fs, &truncated, &attrs, Shaping::Advanced, None);
            buffer.shape_until_scroll(&mut fs, false);
        }
    } else {
        buffer.set_size(&mut fs, Some(wf.ceil()), None);
        buffer.set_text(&mut fs, text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fs, false);
    }

    // Font metrics for decoration placement. `line_y` is the baseline within
    // the run; the ascent is the baseline's offset above the run top.
    let (run_baseline_off, run_ascent, run_width) = buffer
        .layout_runs()
        .next()
        .map(|run| (run.line_y, (run.line_y - run.line_top).max(0.0), run.line_w))
        .unwrap_or((font_size * 0.8, font_size * 0.8, wf));
    let baseline = oy + run_baseline_off;
    let text_rgba = (r, g, bl, 1.0);
    let decoration = text_decoration::resolve(&ctx.db, parent, font_size, text_rgba);

    let clip = ctx.clip;
    let color = CtColor::rgba(r, g, bl, 255);
    buffer.draw(&mut fs, &mut ctx.swash, color, |gx, gy, gw, gh, c| {
        let base = c.a() as f32 / 255.0;
        if base <= 0.0 {
            return;
        }
        for dy in 0..gh as i32 {
            for dx in 0..gw as i32 {
                let (dpx, dpy) = (ox as i32 + gx + dx, oy as i32 + gy + dy);
                let mut alpha = base;
                if let Some(clip) = &clip {
                    alpha *= clip.coverage(dpx as f32 + 0.5, dpy as f32 + 0.5);
                    if alpha <= 0.0 {
                        continue;
                    }
                }
                canvas.blend(dpx, dpy, c.r(), c.g(), c.b(), alpha);
            }
        }
    });
    drop(fs);
    if let Some(dec) = decoration {
        text_decoration::paint(
            canvas,
            &dec,
            ox,
            ox + run_width,
            baseline,
            run_ascent,
            font_size,
            clip.as_ref(),
        );
    }
}

/// Width of the first (single) laid-out line's glyph run.
fn line_run_width(buffer: &Buffer) -> f32 {
    buffer
        .layout_runs()
        .next()
        .map(|run| run.line_w)
        .unwrap_or(0.0)
}

/// If the nearest block ancestor has `text-overflow: ellipsis` together with a
/// clipping `overflow` and single-line (`white-space: nowrap`), return the
/// available inline width for the ellipsized run.
fn text_overflow_ellipsis_box(ctx: &Ctx<'_>, node: NodeId, text_x: f32) -> Option<f32> {
    use lightningcss::properties::overflow::TextOverflow;
    use lightningcss::properties::text::WhiteSpace;
    let mut cur = ctx.tree.parent(node)?;
    // Walk up a few levels to find the formatting block.
    for _ in 0..4 {
        let has_ellipsis = matches!(
            ctx.db.get_property(cur, &PropertyId::TextOverflow(Default::default())),
            Some(Property::TextOverflow(TextOverflow::Ellipsis, _))
        );
        if has_ellipsis && clips_overflow(&ctx.db, cur) {
            // Confirm single-line (nowrap / pre).
            let nowrap = matches!(
                ctx.db.get_property(cur, &PropertyId::WhiteSpace),
                Some(Property::WhiteSpace(WhiteSpace::NoWrap | WhiteSpace::Pre))
            );
            if nowrap {
                let b = ctx.layout.get_node(cur);
                if let (Some(bx), Some(w)) = (b.x, b.width) {
                    // Available inline space: from the text run's own start to
                    // the clipping box's right edge (the run may be inset by
                    // padding or nested inline boxes).
                    return Some((bx.to_f32() + w.to_f32() - text_x).max(0.0));
                }
            }
            return None;
        }
        cur = ctx.tree.parent(cur)?;
    }
    None
}

/// Binary-truncate `text` so it plus an ellipsis fits within `avail` px.
fn truncate_to_width(
    fs: &mut cosmic_text::FontSystem,
    attrs: &cosmic_text::Attrs<'_>,
    text: &str,
    avail: f32,
    font_size: f32,
    line_height: f32,
) -> String {
    let mut measure = |s: &str| -> f32 {
        let mut buf = Buffer::new(fs, Metrics::new(font_size, line_height));
        buf.set_size(fs, None, None);
        buf.set_text(fs, s, attrs, Shaping::Advanced, None);
        buf.shape_until_scroll(fs, false);
        buf.layout_runs().next().map(|r| r.line_w).unwrap_or(0.0)
    };
    let chars: Vec<char> = text.chars().collect();
    let mut n = chars.len();
    // Shrink until the candidate + ellipsis fits.
    while n > 0 {
        let mut cand: String = chars[..n].iter().collect();
        cand.push('\u{2026}');
        if measure(&cand) <= avail {
            return cand;
        }
        n -= 1;
    }
    "\u{2026}".to_string()
}

#[cfg(test)]
mod bg_tiling_tests {
    use super::{axis_layout, tile_sample};
    use lightningcss::properties::background::BackgroundRepeatKeyword as RK;

    #[test]
    fn repeat_tiles_continuously() {
        // 100px box, 30px tile, offset 0: every coord maps into [0, img).
        let (start, step) = axis_layout(RK::Repeat, 0.0, 100.0, 0.0, 30.0);
        assert_eq!((start, step), (0.0, 30.0));
        // Coord 35 → 5px into the second tile → sample 5/30 of the image.
        let s = tile_sample(RK::Repeat, 35.0, start, step, 30.0, 60.0).unwrap();
        assert!((s - 10.0).abs() < 1e-4);
        // Negative-relative coords wrap (offset positioning).
        let s = tile_sample(RK::Repeat, 5.0, 10.0, 30.0, 30.0, 60.0).unwrap();
        assert!((s - 50.0).abs() < 1e-4);
    }

    #[test]
    fn no_repeat_paints_single_tile() {
        let (start, step) = axis_layout(RK::NoRepeat, 0.0, 100.0, 20.0, 30.0);
        assert_eq!((start, step), (20.0, 30.0));
        assert!(tile_sample(RK::NoRepeat, 10.0, start, step, 30.0, 60.0).is_none());
        assert!(tile_sample(RK::NoRepeat, 25.0, start, step, 30.0, 60.0).is_some());
        assert!(tile_sample(RK::NoRepeat, 55.0, start, step, 30.0, 60.0).is_none());
    }

    #[test]
    fn space_pins_edges_with_gaps() {
        // 100px box, 30px tile → 3 tiles, 2 gaps of 5px; step = 35.
        let (start, step) = axis_layout(RK::Space, 0.0, 100.0, 12.0, 30.0);
        assert_eq!(start, 0.0); // offset ignored when spacing
        assert!((step - 35.0).abs() < 1e-4);
        // 32 is in the first gap [30, 35).
        assert!(tile_sample(RK::Space, 32.0, start, step, 30.0, 60.0).is_none());
        // 36 is 1px into the second tile.
        let s = tile_sample(RK::Space, 36.0, start, step, 30.0, 60.0).unwrap();
        assert!((s - 2.0).abs() < 1e-4);
        // Last tile ends flush at 100 (start 70 + 30).
        assert!(tile_sample(RK::Space, 99.0, start, step, 30.0, 60.0).is_some());
    }
}
