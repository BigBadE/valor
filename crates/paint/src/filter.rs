//! `filter` and `backdrop-filter` (Filter Effects Module Level 1).
//!
//! Filters operate on an isolated straight-alpha layer. The filter list is
//! applied left-to-right; each function transforms the whole layer. Supported:
//! `blur()` (separable Gaussian), `brightness/contrast/grayscale/sepia/invert/
//! saturate/hue-rotate/opacity` (per-pixel color operations), and
//! `drop-shadow()` (offset + blurred alpha silhouette painted behind).

use crate::Canvas;
use lightningcss::properties::Property;
use lightningcss::properties::PropertyId;
use lightningcss::properties::effects::{Filter, FilterList};
use lightningcss::values::percentage::NumberOrPercentage;
use rewrite_core::{Database, NodeId};

/// The element's resolved `filter` list, if it paints (non-empty, non-`none`).
pub(crate) fn filter_list<'a>(db: &Database, node: NodeId) -> Option<Vec<Filter<'a>>> {
    match db.get_property(node, &PropertyId::Filter(Default::default())) {
        Some(Property::Filter(FilterList::Filters(fs), _)) if !fs.is_empty() => {
            Some(fs.iter().cloned().collect())
        }
        _ => None,
    }
}

/// The element's resolved `backdrop-filter` list, if any.
pub(crate) fn backdrop_filter_list<'a>(db: &Database, node: NodeId) -> Option<Vec<Filter<'a>>> {
    match db.get_property(node, &PropertyId::BackdropFilter(Default::default())) {
        Some(Property::BackdropFilter(FilterList::Filters(fs), _)) if !fs.is_empty() => {
            Some(fs.iter().cloned().collect())
        }
        _ => None,
    }
}

fn num(v: &NumberOrPercentage) -> f32 {
    match v {
        NumberOrPercentage::Number(n) => *n,
        NumberOrPercentage::Percentage(p) => p.0,
    }
}

/// Apply a filter list in order to a straight-alpha layer, in place (drop-shadow
/// grows into the existing buffer bounds — offsets outside are clipped).
pub(crate) fn apply_filters(layer: &mut Canvas, filters: &[Filter<'_>]) {
    for f in filters {
        match f {
            Filter::Blur(len) => {
                let r = len.to_px().unwrap_or(0.0).max(0.0);
                if r > 0.0 {
                    gaussian_blur(layer, r);
                }
            }
            Filter::Brightness(v) => {
                let m = num(v).max(0.0);
                per_pixel(layer, |c| [c[0] * m, c[1] * m, c[2] * m]);
            }
            Filter::Contrast(v) => {
                let c0 = num(v).max(0.0);
                let off = 0.5 - 0.5 * c0;
                per_pixel(layer, |c| {
                    [c[0] * c0 + off, c[1] * c0 + off, c[2] * c0 + off]
                });
            }
            Filter::Invert(v) => {
                let a = num(v).clamp(0.0, 1.0);
                per_pixel(layer, |c| {
                    [
                        c[0] * (1.0 - a) + (1.0 - c[0]) * a,
                        c[1] * (1.0 - a) + (1.0 - c[1]) * a,
                        c[2] * (1.0 - a) + (1.0 - c[2]) * a,
                    ]
                });
            }
            Filter::Grayscale(v) => {
                let a = num(v).clamp(0.0, 1.0);
                per_pixel(layer, |c| grayscale_matrix(c, a));
            }
            Filter::Sepia(v) => {
                let a = num(v).clamp(0.0, 1.0);
                per_pixel(layer, |c| sepia_matrix(c, a));
            }
            Filter::Saturate(v) => {
                let s = num(v).max(0.0);
                per_pixel(layer, |c| saturate_matrix(c, s));
            }
            Filter::HueRotate(a) => {
                let deg = a.to_degrees();
                per_pixel(layer, |c| hue_rotate_matrix(c, deg));
            }
            Filter::Opacity(v) => {
                let a = num(v).clamp(0.0, 1.0);
                scale_alpha(layer, a);
            }
            Filter::DropShadow(ds) => {
                let dx = ds.x_offset.to_px().unwrap_or(0.0);
                let dy = ds.y_offset.to_px().unwrap_or(0.0);
                let blur = ds.blur.to_px().unwrap_or(0.0).max(0.0);
                let color = crate::css_rgba(&ds.color, Some((0, 0, 0, 1.0)))
                    .unwrap_or((0, 0, 0, 1.0));
                drop_shadow(layer, dx, dy, blur, color);
            }
            Filter::Url(_) => {}
        }
    }
}

/// Standard sRGB color matrices (Filter Effects §7). Values operate on
/// straight (non-premultiplied) color.
fn grayscale_matrix(c: [f32; 3], a: f32) -> [f32; 3] {
    let lin = |r: f32, g: f32, b: f32| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let m = [
        [0.2126 + 0.7874 * (1.0 - a), 0.7152 - 0.7152 * (1.0 - a), 0.0722 - 0.0722 * (1.0 - a)],
        [0.2126 - 0.2126 * (1.0 - a), 0.7152 + 0.2848 * (1.0 - a), 0.0722 - 0.0722 * (1.0 - a)],
        [0.2126 - 0.2126 * (1.0 - a), 0.7152 - 0.7152 * (1.0 - a), 0.0722 + 0.9278 * (1.0 - a)],
    ];
    let _ = lin;
    apply3(c, m)
}

fn sepia_matrix(c: [f32; 3], a: f32) -> [f32; 3] {
    let b = 1.0 - a;
    let m = [
        [0.393 + 0.607 * b, 0.769 - 0.769 * b, 0.189 - 0.189 * b],
        [0.349 - 0.349 * b, 0.686 + 0.314 * b, 0.168 - 0.168 * b],
        [0.272 - 0.272 * b, 0.534 - 0.534 * b, 0.131 + 0.869 * b],
    ];
    apply3(c, m)
}

fn saturate_matrix(c: [f32; 3], s: f32) -> [f32; 3] {
    let m = [
        [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s],
    ];
    apply3(c, m)
}

fn hue_rotate_matrix(c: [f32; 3], deg: f32) -> [f32; 3] {
    let (s, co) = deg.to_radians().sin_cos();
    let m = [
        [
            0.213 + co * 0.787 - s * 0.213,
            0.715 - co * 0.715 - s * 0.715,
            0.072 - co * 0.072 + s * 0.928,
        ],
        [
            0.213 - co * 0.213 + s * 0.143,
            0.715 + co * 0.285 + s * 0.140,
            0.072 - co * 0.072 - s * 0.283,
        ],
        [
            0.213 - co * 0.213 - s * 0.787,
            0.715 - co * 0.715 + s * 0.715,
            0.072 + co * 0.928 + s * 0.072,
        ],
    ];
    apply3(c, m)
}

fn apply3(c: [f32; 3], m: [[f32; 3]; 3]) -> [f32; 3] {
    [
        m[0][0] * c[0] + m[0][1] * c[1] + m[0][2] * c[2],
        m[1][0] * c[0] + m[1][1] * c[1] + m[1][2] * c[2],
        m[2][0] * c[0] + m[2][1] * c[1] + m[2][2] * c[2],
    ]
}

/// Map every pixel's straight color through `f` (alpha untouched).
fn per_pixel(layer: &mut Canvas, f: impl Fn([f32; 3]) -> [f32; 3]) {
    let n = (layer.width as usize) * (layer.height as usize);
    for i in 0..n {
        if layer.data[i * 4 + 3] == 0 {
            continue;
        }
        let c = [
            layer.data[i * 4] as f32 / 255.0,
            layer.data[i * 4 + 1] as f32 / 255.0,
            layer.data[i * 4 + 2] as f32 / 255.0,
        ];
        let o = f(c);
        layer.data[i * 4] = (o[0] * 255.0).round().clamp(0.0, 255.0) as u8;
        layer.data[i * 4 + 1] = (o[1] * 255.0).round().clamp(0.0, 255.0) as u8;
        layer.data[i * 4 + 2] = (o[2] * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

fn scale_alpha(layer: &mut Canvas, a: f32) {
    let n = (layer.width as usize) * (layer.height as usize);
    for i in 0..n {
        layer.data[i * 4 + 3] = (layer.data[i * 4 + 3] as f32 * a).round().clamp(0.0, 255.0) as u8;
    }
}

/// Separable Gaussian blur (three box-blur passes ≈ Gaussian, per the SVG
/// filter recommendation), on premultiplied alpha to avoid dark fringing.
pub(crate) fn gaussian_blur(layer: &mut Canvas, std_dev: f32) {
    if std_dev <= 0.0 {
        return;
    }
    let (w, h) = (layer.width as usize, layer.height as usize);
    if w == 0 || h == 0 {
        return;
    }
    // Premultiply.
    let mut buf = vec![0f32; w * h * 4];
    for i in 0..w * h {
        let a = layer.data[i * 4 + 3] as f32 / 255.0;
        buf[i * 4] = layer.data[i * 4] as f32 / 255.0 * a;
        buf[i * 4 + 1] = layer.data[i * 4 + 1] as f32 / 255.0 * a;
        buf[i * 4 + 2] = layer.data[i * 4 + 2] as f32 / 255.0 * a;
        buf[i * 4 + 3] = a;
    }
    // Box radii approximating a Gaussian (SVG spec: d = floor(s*3*sqrt(2π)/4 + 0.5)).
    let d = (std_dev * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0 + 0.5).floor() as i32;
    let radii = if d % 2 == 1 {
        [d / 2, d / 2, d / 2]
    } else {
        [d / 2, d / 2, (d / 2).max(0)]
    };
    let mut tmp = vec![0f32; w * h * 4];
    for &r in &radii {
        if r <= 0 {
            continue;
        }
        box_blur_h(&buf, &mut tmp, w, h, r);
        box_blur_v(&tmp, &mut buf, w, h, r);
    }
    // Un-premultiply back.
    for i in 0..w * h {
        let a = buf[i * 4 + 3].clamp(0.0, 1.0);
        let un = |c: f32| if a > 0.0 { (c / a).clamp(0.0, 1.0) } else { 0.0 };
        layer.data[i * 4] = (un(buf[i * 4]) * 255.0).round() as u8;
        layer.data[i * 4 + 1] = (un(buf[i * 4 + 1]) * 255.0).round() as u8;
        layer.data[i * 4 + 2] = (un(buf[i * 4 + 2]) * 255.0).round() as u8;
        layer.data[i * 4 + 3] = (a * 255.0).round() as u8;
    }
}

fn box_blur_h(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: i32) {
    let n = (2 * r + 1) as f32;
    for y in 0..h {
        for ch in 0..4 {
            let mut sum = 0.0;
            for k in -r..=r {
                let x = (k.clamp(0, w as i32 - 1)) as usize;
                sum += src[(y * w + x) * 4 + ch];
            }
            for x in 0..w {
                dst[(y * w + x) * 4 + ch] = sum / n;
                let add = ((x as i32 + r + 1).clamp(0, w as i32 - 1)) as usize;
                let sub = ((x as i32 - r).clamp(0, w as i32 - 1)) as usize;
                sum += src[(y * w + add) * 4 + ch] - src[(y * w + sub) * 4 + ch];
            }
        }
    }
}

fn box_blur_v(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: i32) {
    let n = (2 * r + 1) as f32;
    for x in 0..w {
        for ch in 0..4 {
            let mut sum = 0.0;
            for k in -r..=r {
                let y = (k.clamp(0, h as i32 - 1)) as usize;
                sum += src[(y * w + x) * 4 + ch];
            }
            for y in 0..h {
                dst[(y * w + x) * 4 + ch] = sum / n;
                let add = ((y as i32 + r + 1).clamp(0, h as i32 - 1)) as usize;
                let sub = ((y as i32 - r).clamp(0, h as i32 - 1)) as usize;
                sum += src[(add * w + x) * 4 + ch] - src[(sub * w + x) * 4 + ch];
            }
        }
    }
}

/// Paint a blurred, offset, colored silhouette of the layer's alpha *behind*
/// the existing content, then restore the content on top.
fn drop_shadow(layer: &mut Canvas, dx: f32, dy: f32, blur: f32, color: crate::Rgba) {
    let (w, h) = (layer.width, layer.height);
    // Build the shadow layer: colored where the source has alpha, offset.
    let mut shadow = Canvas::transparent(w, h);
    let (idx, idy) = (dx.round() as i32, dy.round() as i32);
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let sx = x - idx;
            let sy = y - idy;
            if sx < 0 || sy < 0 || sx >= w as i32 || sy >= h as i32 {
                continue;
            }
            let sa = layer.data[((sy as usize * w as usize) + sx as usize) * 4 + 3];
            if sa == 0 {
                continue;
            }
            let di = ((y as usize * w as usize) + x as usize) * 4;
            shadow.data[di] = color.0;
            shadow.data[di + 1] = color.1;
            shadow.data[di + 2] = color.2;
            shadow.data[di + 3] = (sa as f32 * color.3).round() as u8;
        }
    }
    if blur > 0.0 {
        gaussian_blur(&mut shadow, blur);
    }
    // Composite original content over the shadow.
    shadow.composite(layer, 1.0);
    layer.data.copy_from_slice(&shadow.data);
}
