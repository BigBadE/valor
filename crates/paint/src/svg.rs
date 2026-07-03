//! SVG rasterization via `resvg`/`usvg`/`tiny-skia`.
//!
//! Valor treats SVG (inline `<svg>`, `<img src="*.svg">`, and CSS
//! `background-image: url(*.svg)`) as a raster replaced element: the SVG is
//! parsed and rendered into an RGBA8 buffer, then blitted by the paint
//! compositor exactly like a decoded PNG/JPEG. This is the pragmatic path —
//! Valor's compositor already blits RGBA rasters — so no separate vector paint
//! path is needed.
//!
//! Intrinsic sizing (how large the SVG box is in layout) is handled upstream in
//! the styler from the `width`/`height` attributes and `viewBox`; here we only
//! turn bytes + a *device pixel* target size into pixels.

use super::{DecodedImage, ImageStore};
use rewrite_core::{Database, NodeId};
use rewrite_html::{DomTree, NodeData};
use rewrite_renderer::LayoutState;
use std::collections::HashMap;

/// A retained SVG document: its serialized source bytes plus the resolved
/// `currentColor` (the embedding element's computed `color`; inline `<svg>`
/// only — external SVG documents don't inherit the embedder's color).
pub struct SvgSource {
    pub bytes: Vec<u8>,
    pub current_color: Option<(u8, u8, u8)>,
}

/// Raw SVG documents keyed by the element they belong to (an `<img>`, a
/// backgrounded element, or an inline `<svg>`), retained after the initial
/// natural-size rasterization so a post-layout pass can re-rasterize each at
/// its used box size for crisp output.
pub type SvgSources = HashMap<NodeId, SvgSource>;

/// The intrinsic (natural) size of an SVG document in CSS px, as reported by
/// usvg after resolving `width`/`height`/`viewBox` per the SVG sizing rules.
pub struct SvgIntrinsic {
    pub width: f32,
    pub height: f32,
}

/// Parse `bytes` as an SVG and report its intrinsic size, or `None` if the SVG
/// is malformed / has no resolvable size.
pub fn svg_intrinsic_size(bytes: &[u8]) -> Option<SvgIntrinsic> {
    let tree = parse(bytes)?;
    let size = tree.size();
    Some(SvgIntrinsic {
        width: size.width(),
        height: size.height(),
    })
}

/// Rasterize `bytes` (an SVG document) into an RGBA8 [`DecodedImage`] at the
/// given device pixel size. When `target` is `None`, the SVG is rendered at its
/// intrinsic size. Returns `None` for a malformed SVG or a zero target.
///
/// `current_color` (r, g, b) resolves `currentColor` in the SVG against the
/// element's computed `color` (the standard icon-tinting mechanism).
pub fn rasterize_svg(
    bytes: &[u8],
    target: Option<(u32, u32)>,
    current_color: Option<(u8, u8, u8)>,
) -> Option<DecodedImage> {
    // usvg has no notion of the embedding document's `color`, so resolve
    // `currentColor` textually before parsing (the keyword is case-insensitive).
    let substituted = current_color.and_then(|rgb| substitute_current_color(bytes, rgb));
    let bytes = substituted.as_deref().unwrap_or(bytes);
    let tree = parse(bytes)?;
    let size = tree.size();
    let (nat_w, nat_h) = (size.width(), size.height());
    if nat_w <= 0.0 || nat_h <= 0.0 {
        return None;
    }

    let (out_w, out_h) = match target {
        Some((w, h)) => (w, h),
        None => (nat_w.ceil() as u32, nat_h.ceil() as u32),
    };
    if out_w == 0 || out_h == 0 {
        return None;
    }

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)?;
    // Scale the SVG's natural viewport to fill the target box (non-uniform
    // scale, matching how a replaced raster is stretched to its used box; the
    // `preserveAspectRatio` letterboxing within the SVG is honored by usvg).
    let transform =
        resvg::tiny_skia::Transform::from_scale(out_w as f32 / nat_w, out_h as f32 / nat_h);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny-skia pixmaps are premultiplied RGBA; the compositor expects
    // straight (non-premultiplied) alpha, so unpremultiply.
    let mut rgba = pixmap.take();
    unpremultiply(&mut rgba);

    Some(DecodedImage {
        width: out_w,
        height: out_h,
        rgba,
    })
}

/// Replace every case-insensitive `currentColor` keyword in the SVG source with
/// `rgb(r,g,b)`. Returns `None` when the keyword doesn't appear (no work).
/// Textual substitution is safe here: the token is an SVG/CSS color keyword and
/// the character sequence has no other meaning in SVG source.
fn substitute_current_color(bytes: &[u8], (r, g, b): (u8, u8, u8)) -> Option<Vec<u8>> {
    const NEEDLE: &[u8] = b"currentcolor";
    let lower: Vec<u8> = bytes.iter().map(u8::to_ascii_lowercase).collect();
    if !lower.windows(NEEDLE.len()).any(|w| w == NEEDLE) {
        return None;
    }
    let color = format!("rgb({r},{g},{b})");
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if lower[i..].starts_with(NEEDLE) {
            out.extend_from_slice(color.as_bytes());
            i += NEEDLE.len();
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Serialize every top-level inline `<svg>` element's subtree back to SVG
/// source, rasterize it at natural size into an `<img>`-style image store, and
/// retain the source bytes (plus the element's computed `color` for
/// `currentColor`) for post-layout re-rasterization. Inline `<svg>` is a
/// replaced element: the styler already gives it an intrinsic size (from
/// `width`/`height`/`viewBox`), and painting reuses the same `blit_image` path
/// as `<img>` via the image store.
pub fn collect_inline_svgs(tree: &DomTree, db: &Database, svg_srcs: &mut SvgSources) -> ImageStore {
    let mut store = ImageStore::new();
    for n in 0..tree.nodes.count() as u32 {
        let node = NodeId(n);
        if !is_svg_element(tree, node) {
            continue;
        }
        // A nested <svg> is rendered by its outermost ancestor's serialization.
        let mut ancestor = tree.parent(node);
        let mut nested = false;
        while let Some(a) = ancestor {
            if is_svg_element(tree, a) {
                nested = true;
                break;
            }
            ancestor = tree.parent(a);
        }
        if nested {
            continue;
        }
        let mut out = String::new();
        serialize_svg(tree, node, &mut out);
        let bytes = out.into_bytes();
        let (r, g, b, _) = super::text_color(db, node);
        let current_color = Some((r, g, b));
        if let Some(svg) = rasterize_svg(&bytes, None, current_color) {
            svg_srcs.insert(
                node,
                SvgSource {
                    bytes,
                    current_color,
                },
            );
            store.insert(node, svg);
        }
    }
    store
}

/// Re-rasterize each retained SVG source at its used (laid-out) content-box
/// size so upscaled icons/logos stay crisp instead of being nearest-neighbor
/// scaled from natural size. Falls back to the existing natural-size raster
/// when the box has no resolved size.
pub fn rasterize_svgs_at_box_size(
    svg_srcs: &SvgSources,
    layout: &LayoutState,
    store: &mut ImageStore,
) {
    for (&node, src) in svg_srcs {
        let b = layout.get_node(node);
        let (Some(w), Some(h)) = (b.width, b.height) else {
            continue;
        };
        let (wpx, hpx) = (w.to_f32().round() as u32, h.to_f32().round() as u32);
        if wpx == 0 || hpx == 0 {
            continue;
        }
        if let Some(svg) = rasterize_svg(&src.bytes, Some((wpx, hpx)), src.current_color) {
            store.insert(node, svg);
        }
    }
}

/// Is `node` an element whose tag is `svg` (any case)?
fn is_svg_element(tree: &DomTree, node: NodeId) -> bool {
    matches!(
        tree.get_node(node),
        Some(NodeData::Element { tag, .. })
            if tree.interner.resolve(tag).eq_ignore_ascii_case("svg")
    )
}

/// Serialize a DOM subtree as XML/SVG text (elements, attributes, text). SVG is
/// XML, so a straightforward recursive serialization reconstructs a standalone
/// document that usvg can parse. Attribute values are minimally escaped.
fn serialize_svg(tree: &DomTree, node: NodeId, out: &mut String) {
    match tree.get_node(node) {
        Some(NodeData::Element { tag, .. }) => {
            let tag = tree.interner.resolve(tag);
            out.push('<');
            out.push_str(tag);
            for name in tree.attribute_names(node) {
                if let Some(value) = tree.node_attribute(node, &name) {
                    out.push(' ');
                    out.push_str(&name);
                    out.push_str("=\"");
                    for c in value.chars() {
                        match c {
                            '&' => out.push_str("&amp;"),
                            '<' => out.push_str("&lt;"),
                            '"' => out.push_str("&quot;"),
                            _ => out.push(c),
                        }
                    }
                    out.push('"');
                }
            }
            out.push('>');
            for child in tree.children(node) {
                serialize_svg(tree, child, out);
            }
            out.push_str("</");
            out.push_str(&tag);
            out.push('>');
        }
        Some(NodeData::Text(t)) => {
            for c in t.chars() {
                match c {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    _ => out.push(c),
                }
            }
        }
        _ => {}
    }
}

fn parse(bytes: &[u8]) -> Option<resvg::usvg::Tree> {
    let opt = resvg::usvg::Options::default();
    resvg::usvg::Tree::from_data(bytes, &opt).ok()
}

/// Convert premultiplied RGBA8 (tiny-skia output) to straight alpha in place.
fn unpremultiply(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a == 0 || a == 255 {
            continue;
        }
        let a_f = a as f32 / 255.0;
        px[0] = (px[0] as f32 / a_f).round().min(255.0) as u8;
        px[1] = (px[1] as f32 / a_f).round().min(255.0) as u8;
        px[2] = (px[2] as f32 / a_f).round().min(255.0) as u8;
    }
}
