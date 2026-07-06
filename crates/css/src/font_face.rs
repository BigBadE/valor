//! `@font-face` rule extraction.
//!
//! Surfaces the data lightningcss parses for an `@font-face` block into a
//! plain, owned descriptor (`FontFaceRule`) that the page layer can act on:
//! fetch the referenced font file, decode it, and register it with the text
//! system under the CSS `font-family` name.

use lightningcss::printer::PrinterOptions;
use lightningcss::properties::font::FontFamily;
use lightningcss::rules::font_face::{
    FontFaceProperty, FontFaceRule as LcssFontFaceRule, FontStyle as LcssFontStyle, Source,
};
use lightningcss::traits::ToCss as _;

/// The `font-style` a `@font-face` declares it provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontFaceStyle {
    /// `font-style: normal` (the default when the descriptor is absent).
    #[default]
    Normal,
    /// `font-style: italic`.
    Italic,
    /// `font-style: oblique [angle]` — the angle is not tracked; treated like
    /// italic for matching purposes.
    Oblique,
}

/// A hint about the container format of a `src: url(...) format(...)` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFormatHint {
    /// `format("woff")`.
    Woff,
    /// `format("woff2")`.
    Woff2,
    /// `format("truetype")`.
    TrueType,
    /// `format("opentype")`.
    OpenType,
    /// `format("embedded-opentype")` — not supported for loading.
    EmbeddedOpenType,
    /// `format("collection")`.
    Collection,
    /// `format("svg")` — not supported for loading.
    Svg,
    /// An unrecognized / unspecified format string.
    Unknown,
}

/// A single `src` entry from an `@font-face` rule, in declared order.
#[derive(Debug, Clone)]
pub enum FontFaceSource {
    /// `src: url(...) [format(...)]` — an external font file to fetch.
    Url {
        /// The raw (possibly relative) URL string.
        url: String,
        /// The `format(...)` hint, if present.
        format: Option<FontFormatHint>,
    },
    /// `src: local(...)` — a locally installed font by name. Matched by
    /// deferring to the system font database rather than fetching.
    Local(String),
}

/// A parsed `@font-face` rule with owned data.
#[derive(Debug, Clone)]
pub struct FontFaceRule {
    /// The CSS `font-family` name this face is registered under.
    pub family: String,
    /// `src` entries, in declared (preference) order.
    pub sources: Vec<FontFaceSource>,
    /// `font-weight` range as `(min, max)`. A single value has `min == max`.
    /// Defaults to `(400.0, 400.0)` when the descriptor is absent.
    pub weight: (f32, f32),
    /// `font-style` the face provides.
    pub style: FontFaceStyle,
}

impl FontFaceRule {
    /// Extract a [`FontFaceRule`] from a lightningcss `@font-face` rule.
    ///
    /// Returns `None` when the rule has no usable `font-family` name or no
    /// `src` sources (a face we could never match or load).
    pub fn from_lightningcss(rule: &LcssFontFaceRule<'_>) -> Option<Self> {
        let mut family: Option<String> = None;
        let mut sources: Vec<FontFaceSource> = Vec::new();
        let mut weight = (400.0_f32, 400.0_f32);
        let mut style = FontFaceStyle::Normal;

        for property in &rule.properties {
            match property {
                FontFaceProperty::FontFamily(fam) => {
                    family = family_name(fam);
                }
                FontFaceProperty::Source(srcs) => {
                    for src in srcs {
                        if let Some(parsed) = convert_source(src) {
                            sources.push(parsed);
                        }
                    }
                }
                FontFaceProperty::FontWeight(range) => {
                    weight = weight_range(range);
                }
                FontFaceProperty::FontStyle(font_style) => {
                    style = match font_style {
                        LcssFontStyle::Normal => FontFaceStyle::Normal,
                        LcssFontStyle::Italic => FontFaceStyle::Italic,
                        LcssFontStyle::Oblique(_) => FontFaceStyle::Oblique,
                    };
                }
                // font-display / unicode-range / font-stretch / custom: parsed
                // and preserved by lightningcss but not needed for the load +
                // metric-matching path. unicode-range in particular only
                // affects *which* glyphs a face supplies, not the metrics of a
                // face that does supply them, so ignoring it is safe for
                // layout matching.
                _ => {}
            }
        }

        let family = family?;
        if sources.is_empty() {
            return None;
        }
        Some(Self {
            family,
            sources,
            weight,
            style,
        })
    }
}

/// Extract the family name string from a `@font-face` `font-family` descriptor.
fn family_name(fam: &FontFamily<'_>) -> Option<String> {
    match fam {
        FontFamily::FamilyName(name) => {
            let css = name.to_css_string(PrinterOptions::default()).ok()?;
            let trimmed = css
                .trim_start_matches(['\'', '"'])
                .trim_end_matches(['\'', '"']);
            Some(trimmed.to_owned())
        }
        // A generic family (serif, sans-serif, ...) as an @font-face name is
        // invalid; skip it.
        FontFamily::Generic(_) => None,
    }
}

/// Convert a lightningcss `src` entry into a [`FontFaceSource`].
fn convert_source(src: &Source<'_>) -> Option<FontFaceSource> {
    match src {
        Source::Url(url_source) => {
            let url = url_source.url.url.as_ref().to_owned();
            let format = url_source.format.as_ref().map(format_hint);
            Some(FontFaceSource::Url { url, format })
        }
        Source::Local(fam) => family_name(fam).map(FontFaceSource::Local),
    }
}

/// Map a lightningcss `format(...)` hint to our enum.
fn format_hint(format: &lightningcss::rules::font_face::FontFormat<'_>) -> FontFormatHint {
    use lightningcss::rules::font_face::FontFormat;
    match format {
        FontFormat::WOFF => FontFormatHint::Woff,
        FontFormat::WOFF2 => FontFormatHint::Woff2,
        FontFormat::TrueType => FontFormatHint::TrueType,
        FontFormat::OpenType => FontFormatHint::OpenType,
        FontFormat::EmbeddedOpenType => FontFormatHint::EmbeddedOpenType,
        FontFormat::Collection => FontFormatHint::Collection,
        FontFormat::SVG => FontFormatHint::Svg,
        FontFormat::String(_) => FontFormatHint::Unknown,
    }
}

/// Resolve a `@font-face` `font-weight` descriptor to a numeric `(min, max)`
/// range. A single value collapses to `min == max`.
fn weight_range(
    range: &lightningcss::values::size::Size2D<lightningcss::properties::font::FontWeight>,
) -> (f32, f32) {
    let lo = weight_value(&range.0);
    let hi = weight_value(&range.1);
    (lo.min(hi), lo.max(hi))
}

/// Resolve a single `@font-face` `font-weight` value to a number.
fn weight_value(weight: &lightningcss::properties::font::FontWeight) -> f32 {
    use lightningcss::properties::font::{AbsoluteFontWeight, FontWeight};
    match weight {
        FontWeight::Absolute(abs) => match abs {
            AbsoluteFontWeight::Normal => 400.0,
            AbsoluteFontWeight::Bold => 700.0,
            AbsoluteFontWeight::Weight(val) => *val,
        },
        FontWeight::Bolder => 700.0,
        FontWeight::Lighter => 300.0,
    }
}
