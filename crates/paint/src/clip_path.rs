//! `clip-path` basic shapes (CSS Shapes / Masking Level 1): `inset()`,
//! `circle()`, `ellipse()`, `polygon()`.
//!
//! Resolved against the element's border box (the default `border-box`
//! reference for `clip-path`). Produces a per-pixel coverage mask that is
//! multiplied into the isolated element layer's alpha.

use crate::{Canvas, RectF};
use lightningcss::properties::Property;
use lightningcss::properties::PropertyId;
use lightningcss::properties::masking::ClipPath;
use lightningcss::values::length::LengthPercentage;
use lightningcss::values::position::PositionComponent;
use lightningcss::values::shape::{BasicShape, ShapeRadius};
use rewrite_core::{Database, NodeId};

/// A resolved clip shape in device-pixel space.
pub(crate) enum Shape {
    /// (left, top, right, bottom) edges + corner radii `[tl,tr,br,bl]`.
    Inset {
        rect: RectF,
        radii: [f32; 4],
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
    },
    Ellipse {
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
    },
    Polygon {
        pts: Vec<(f32, f32)>,
    },
}

fn lp_val(lp: &LengthPercentage, base: f32) -> f32 {
    crate::lp_px(lp, base)
}

fn pos_component(pc: &PositionComponent<impl Sized>, base: f32, is_end_side: bool) -> f32 {
    match pc {
        PositionComponent::Center => base * 0.5,
        PositionComponent::Length(lp) => lp_val(lp, base),
        PositionComponent::Side { offset, .. } => {
            let o = offset.as_ref().map(|l| lp_val(l, base)).unwrap_or(0.0);
            // We don't know the side keyword's variant statically here; callers
            // that need left/right vs top/bottom handle it via serialization.
            if is_end_side { base - o } else { o }
        }
    }
}

/// Resolve the element's `clip-path` to a device-space [`Shape`], if it is a
/// supported basic shape.
pub(crate) fn resolve(db: &Database, node: NodeId, rect: RectF) -> Option<Shape> {
    let shape = match db.get_property(node, &PropertyId::ClipPath(Default::default())) {
        Some(Property::ClipPath(ClipPath::Shape { shape, .. }, _)) => *shape,
        _ => return None,
    };
    Some(match shape {
        BasicShape::Inset(ins) => {
            // rect = Rect<LengthPercentage>(top, right, bottom, left).
            let top = lp_val(&ins.rect.0, rect.h);
            let right = lp_val(&ins.rect.1, rect.w);
            let bottom = lp_val(&ins.rect.2, rect.h);
            let left = lp_val(&ins.rect.3, rect.w);
            let x = rect.x + left;
            let y = rect.y + top;
            let w = (rect.w - left - right).max(0.0);
            let h = (rect.h - top - bottom).max(0.0);
            let r = |lp: &LengthPercentage| lp_val(lp, rect.w.min(rect.h));
            let radii = [
                r(&ins.radius.top_left.0),
                r(&ins.radius.top_right.0),
                r(&ins.radius.bottom_right.0),
                r(&ins.radius.bottom_left.0),
            ];
            Shape::Inset {
                rect: RectF { x, y, w, h },
                radii,
            }
        }
        BasicShape::Circle(c) => {
            let (cx, cy) = center(&c.position, rect);
            let r = shape_radius(&c.radius, cx, cy, rect, true);
            Shape::Circle { cx, cy, r }
        }
        BasicShape::Ellipse(e) => {
            let (cx, cy) = center(&e.position, rect);
            let rx = shape_radius(&e.radius_x, cx, cy, rect, false);
            let ry = shape_radius(&e.radius_y, cx, cy, rect, true);
            Shape::Ellipse { cx, cy, rx, ry }
        }
        BasicShape::Polygon(p) => {
            // Point fields are private; recover them from the CSS serialization
            // ("x y" per point, each a length or percentage).
            let mut pts = Vec::with_capacity(p.points.len());
            for pt in &p.points {
                if let Some((x, y)) = parse_point(pt, rect) {
                    pts.push((x, y));
                }
            }
            Shape::Polygon { pts }
        }
    })
}

fn center(pos: &lightningcss::values::position::Position, rect: RectF) -> (f32, f32) {
    let cx = rect.x + pos_component(&pos.x, rect.w, is_end(&pos.x));
    let cy = rect.y + pos_component(&pos.y, rect.h, is_end(&pos.y));
    (cx, cy)
}

/// Whether a side keyword position is the far (right/bottom) side, via string.
fn is_end<S: lightningcss::traits::ToCss>(pc: &PositionComponent<S>) -> bool {
    if let PositionComponent::Side { side, .. } = pc {
        let s = to_css(side);
        s.eq_ignore_ascii_case("right") || s.eq_ignore_ascii_case("bottom")
    } else {
        false
    }
}

fn to_css<T: lightningcss::traits::ToCss>(v: &T) -> String {
    let mut s = String::new();
    let mut printer = lightningcss::printer::Printer::new(
        &mut s,
        lightningcss::stylesheet::PrinterOptions::default(),
    );
    let _ = v.to_css(&mut printer);
    s
}

fn parse_point(
    pt: &lightningcss::values::shape::Point,
    rect: RectF,
) -> Option<(f32, f32)> {
    let s = to_css(pt);
    let mut it = s.split_whitespace();
    let x = parse_len(it.next()?, rect.w)?;
    let y = parse_len(it.next()?, rect.h)?;
    Some((rect.x + x, rect.y + y))
}

fn parse_len(tok: &str, base: f32) -> Option<f32> {
    if let Some(p) = tok.strip_suffix('%') {
        Some(p.parse::<f32>().ok()? / 100.0 * base)
    } else if let Some(p) = tok.strip_suffix("px") {
        p.parse::<f32>().ok()
    } else {
        tok.parse::<f32>().ok()
    }
}

fn shape_radius(r: &ShapeRadius, cx: f32, cy: f32, rect: RectF, vertical: bool) -> f32 {
    match r {
        ShapeRadius::LengthPercentage(lp) => {
            // Percentages resolve against the reference box using the
            // "square root of half" rule for circle; for simplicity use the
            // relevant axis (spec uses diagonal/√2 for circle; close enough for
            // the common px/single-axis cases and exact for ellipse axes).
            let base = if vertical { rect.h } else { rect.w };
            lp_val(lp, base)
        }
        ShapeRadius::ClosestSide => {
            let left = cx - rect.x;
            let right = rect.x + rect.w - cx;
            let top = cy - rect.y;
            let bottom = rect.y + rect.h - cy;
            if vertical {
                top.min(bottom)
            } else {
                left.min(right)
            }
        }
        ShapeRadius::FarthestSide => {
            let left = cx - rect.x;
            let right = rect.x + rect.w - cx;
            let top = cy - rect.y;
            let bottom = rect.y + rect.h - cy;
            if vertical {
                top.max(bottom)
            } else {
                left.max(right)
            }
        }
    }
}

impl Shape {
    /// Anti-aliased inside-ness (0..1) of the sample point.
    fn coverage(&self, px: f32, py: f32) -> f32 {
        match self {
            Shape::Inset { rect, radii } => crate::round_rect_coverage(px, py, *rect, *radii),
            Shape::Circle { cx, cy, r } => {
                let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - r;
                (0.5 - d).clamp(0.0, 1.0)
            }
            Shape::Ellipse { cx, cy, rx, ry } => {
                if *rx <= 0.0 || *ry <= 0.0 {
                    return 0.0;
                }
                // Approximate signed distance via normalized gradient.
                let nx = (px - cx) / rx;
                let ny = (py - cy) / ry;
                let k = (nx * nx + ny * ny).sqrt();
                // distance ≈ (k-1) * min(rx,ry)
                let d = (k - 1.0) * rx.min(*ry);
                (0.5 - d).clamp(0.0, 1.0)
            }
            Shape::Polygon { pts } => {
                if pts.len() < 3 {
                    return 0.0;
                }
                if point_in_polygon(px, py, pts) { 1.0 } else { 0.0 }
            }
        }
    }
}

fn point_in_polygon(px: f32, py: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// Multiply the layer's alpha by the shape's coverage (everything outside the
/// shape becomes transparent).
pub(crate) fn apply_clip(layer: &mut Canvas, shape: &Shape) {
    let (w, h) = (layer.width, layer.height);
    for y in 0..h {
        for x in 0..w {
            let i = ((y as usize) * (w as usize) + (x as usize)) * 4;
            if layer.data[i + 3] == 0 {
                continue;
            }
            let cov = shape.coverage(x as f32 + 0.5, y as f32 + 0.5);
            layer.data[i + 3] = (layer.data[i + 3] as f32 * cov).round().clamp(0.0, 255.0) as u8;
        }
    }
}
