//! `@media` query evaluation against a fixed viewport.
//!
//! The cascade is otherwise viewport-independent, but `@media` makes rule
//! application depend on the viewport size (and a few environment features). We
//! evaluate each query once, at parse time, against the page's load-time
//! viewport: a matching `@media` block contributes its nested rules to the
//! cascade in source order; a non-matching one is dropped.
//!
//! This handles the layout-affecting features precisely — `width`/`height`
//! (incl. `min-`/`max-` and range/interval syntax), `orientation`, and
//! `aspect-ratio` — plus a handful of discrete features resolved to typical
//! desktop-Chrome defaults (`hover`, `pointer`, `prefers-color-scheme: light`,
//! …). Unrecognized features evaluate to `false`. A viewport *resize* does not
//! currently re-evaluate `@media` (the cascade would need re-running); this is
//! correct for a fixed viewport, which is what the headless/benchmark paths use.

use lightningcss::media_query::{
    MediaCondition, MediaFeature, MediaFeatureComparison, MediaFeatureId, MediaFeatureName,
    MediaFeatureValue, MediaList, MediaQuery, MediaType, Operator, Qualifier, QueryFeature,
};
use lightningcss::values::length::{Length, LengthValue};

/// CSS pixels per `em`/`rem` when no font context applies, per the media-query
/// rules (font-relative units resolve against the initial font size).
const INITIAL_FONT_PX: f64 = 16.0;

/// Evaluate a media list (the comma-separated query list of an `@media` rule)
/// against the viewport in CSS pixels. An empty list matches everything; a
/// non-empty list matches if any of its queries matches (comma = logical OR).
#[must_use]
pub fn media_list_matches(list: &MediaList, viewport_width: u32, viewport_height: u32) -> bool {
    if list.media_queries.is_empty() {
        return true;
    }
    list.media_queries
        .iter()
        .any(|query| query_matches(query, viewport_width, viewport_height))
}

/// Evaluate a single media query (`[not|only] <type> and <condition>`).
fn query_matches(query: &MediaQuery, viewport_width: u32, viewport_height: u32) -> bool {
    // We present as a screen, so `screen`/`all` match and other types don't.
    let type_matches = matches!(query.media_type, MediaType::All | MediaType::Screen);
    let condition_matches = query
        .condition
        .as_ref()
        .is_none_or(|cond| condition_matches(cond, viewport_width, viewport_height));
    let matches = type_matches && condition_matches;
    // `not` inverts the whole query; `only` (legacy) matches like a bare query.
    if query.qualifier == Some(Qualifier::Not) {
        !matches
    } else {
        matches
    }
}

/// Evaluate a media condition tree (feature / `not` / `and` / `or`).
fn condition_matches(condition: &MediaCondition, width: u32, height: u32) -> bool {
    match condition {
        MediaCondition::Feature(feature) => feature_matches(feature, width, height),
        MediaCondition::Not(inner) => !condition_matches(inner, width, height),
        MediaCondition::Operation {
            operator,
            conditions,
        } => match operator {
            Operator::And => conditions
                .iter()
                .all(|cond| condition_matches(cond, width, height)),
            Operator::Or => conditions
                .iter()
                .any(|cond| condition_matches(cond, width, height)),
        },
        // Unknown / unparsed conditions are treated as non-matching.
        MediaCondition::Unknown(_) => false,
    }
}

/// Evaluate one media feature (`(min-width: 600px)`, `(orientation: …)`, …).
fn feature_matches(feature: &MediaFeature, width: u32, height: u32) -> bool {
    use MediaFeatureComparison::Equal;
    match feature {
        QueryFeature::Boolean { name } => boolean_feature(name, width, height),
        QueryFeature::Plain { name, value } => compare(name, Equal, value, width, height),
        QueryFeature::Range {
            name,
            operator,
            value,
        } => compare(name, *operator, value, width, height),
        QueryFeature::Interval {
            name,
            start,
            start_operator,
            end,
            end_operator,
        } => {
            // `(a < feature < b)` is stored as `a start_op feature end_op b`;
            // the lower bound becomes `feature (opposite start_op) a`.
            compare(name, opposite(*start_operator), start, width, height)
                && compare(name, *end_operator, end, width, height)
        }
    }
}

/// Evaluate a valueless boolean feature like `(width)` or `(grid)`.
fn boolean_feature(name: &MediaFeatureName<MediaFeatureId>, width: u32, height: u32) -> bool {
    match standard_id(name) {
        // `(width)`/`(height)` are true when the dimension is non-zero.
        Some(MediaFeatureId::Width) => width > 0,
        Some(MediaFeatureId::Height) => height > 0,
        Some(MediaFeatureId::Color) => true,
        // We are not a grid/monochrome device.
        Some(MediaFeatureId::Grid | MediaFeatureId::Monochrome) => false,
        _ => false,
    }
}

/// Compare a feature against `value` using `operator`, given the viewport.
fn compare(
    name: &MediaFeatureName<MediaFeatureId>,
    operator: MediaFeatureComparison,
    value: &MediaFeatureValue,
    width: u32,
    height: u32,
) -> bool {
    let Some(id) = standard_id(name) else {
        return false;
    };
    match id {
        MediaFeatureId::Width => numeric_compare(f64::from(width), operator, value),
        MediaFeatureId::Height => numeric_compare(f64::from(height), operator, value),
        MediaFeatureId::AspectRatio => aspect_ratio_compare(width, height, operator, value),
        MediaFeatureId::Orientation => orientation_matches(width, height, value),
        // Discrete environment features resolved to desktop-Chrome defaults.
        _ => discrete_feature(id, value),
    }
}

/// Resolve the standard feature id, if this name is a standard feature.
fn standard_id(name: &MediaFeatureName<MediaFeatureId>) -> Option<MediaFeatureId> {
    match name {
        MediaFeatureName::Standard(id) => Some(*id),
        MediaFeatureName::Custom(_) | MediaFeatureName::Unknown(_) => None,
    }
}

/// Compare a numeric viewport dimension (CSS px) against a feature value.
fn numeric_compare(
    current: f64,
    operator: MediaFeatureComparison,
    value: &MediaFeatureValue,
) -> bool {
    let Some(target) = value_to_px(value) else {
        return false;
    };
    compare_numbers(current, operator, target)
}

/// Compare `aspect-ratio` (width / height) against a ratio (or number) value.
fn aspect_ratio_compare(
    width: u32,
    height: u32,
    operator: MediaFeatureComparison,
    value: &MediaFeatureValue,
) -> bool {
    if height == 0 {
        return false;
    }
    let current = f64::from(width) / f64::from(height);
    let target = match value {
        MediaFeatureValue::Ratio(ratio) => {
            let denom = f64::from(ratio.1);
            if denom == 0.0 {
                return false;
            }
            f64::from(ratio.0) / denom
        }
        MediaFeatureValue::Number(num) => f64::from(*num),
        MediaFeatureValue::Integer(int) => f64::from(*int),
        _ => return false,
    };
    compare_numbers(current, operator, target)
}

/// Evaluate `(orientation: landscape|portrait)`.
fn orientation_matches(width: u32, height: u32, value: &MediaFeatureValue) -> bool {
    let MediaFeatureValue::Ident(ident) = value else {
        return false;
    };
    let landscape = width >= height;
    match ident.0.as_ref() {
        "landscape" => landscape,
        "portrait" => !landscape,
        _ => false,
    }
}

/// Resolve discrete environment features (`hover`, `pointer`,
/// `prefers-color-scheme`, …) to typical desktop-Chrome defaults. Anything not
/// modeled here is treated as non-matching.
fn discrete_feature(id: MediaFeatureId, value: &MediaFeatureValue) -> bool {
    let MediaFeatureValue::Ident(ident) = value else {
        return false;
    };
    let ident = ident.0.as_ref();
    match id {
        MediaFeatureId::Hover | MediaFeatureId::AnyHover => ident == "hover",
        MediaFeatureId::Pointer | MediaFeatureId::AnyPointer => ident == "fine",
        MediaFeatureId::PrefersColorScheme => ident == "light",
        MediaFeatureId::PrefersReducedMotion => ident == "no-preference",
        MediaFeatureId::PrefersReducedTransparency => ident == "no-preference",
        MediaFeatureId::Scripting => ident == "enabled",
        MediaFeatureId::Update => ident == "fast",
        _ => false,
    }
}

/// Convert a length/number feature value to CSS pixels.
fn value_to_px(value: &MediaFeatureValue) -> Option<f64> {
    match value {
        MediaFeatureValue::Length(length) => length_to_px(length),
        MediaFeatureValue::Number(num) => Some(f64::from(*num)),
        MediaFeatureValue::Integer(int) => Some(f64::from(*int)),
        _ => None,
    }
}

/// Convert a [`Length`] to CSS pixels, resolving font-relative units against
/// the initial font size (media queries have no element font context).
fn length_to_px(length: &Length) -> Option<f64> {
    match length {
        Length::Value(LengthValue::Em(value) | LengthValue::Rem(value)) => {
            Some(f64::from(*value) * INITIAL_FONT_PX)
        }
        other => other.to_px().map(f64::from),
    }
}

/// Apply a comparison operator. `Equal` allows half-a-pixel slack so an exact
/// `(width: 800px)` is robust to float representation.
fn compare_numbers(current: f64, operator: MediaFeatureComparison, target: f64) -> bool {
    match operator {
        MediaFeatureComparison::Equal => (current - target).abs() < 0.5,
        MediaFeatureComparison::GreaterThan => current > target,
        MediaFeatureComparison::GreaterThanEqual => current >= target,
        MediaFeatureComparison::LessThan => current < target,
        MediaFeatureComparison::LessThanEqual => current <= target,
    }
}

/// The comparison you get by swapping the two operands (used to normalize the
/// lower bound of an interval feature).
fn opposite(operator: MediaFeatureComparison) -> MediaFeatureComparison {
    match operator {
        MediaFeatureComparison::GreaterThan => MediaFeatureComparison::LessThan,
        MediaFeatureComparison::GreaterThanEqual => MediaFeatureComparison::LessThanEqual,
        MediaFeatureComparison::LessThan => MediaFeatureComparison::GreaterThan,
        MediaFeatureComparison::LessThanEqual => MediaFeatureComparison::GreaterThanEqual,
        MediaFeatureComparison::Equal => MediaFeatureComparison::Equal,
    }
}

#[cfg(test)]
#[allow(
    clippy::missing_panics_doc,
    clippy::expect_used,
    reason = "unit tests assert and may panic by design"
)]
mod tests {
    use super::*;
    use lightningcss::rules::CssRule;
    use lightningcss::stylesheet::{ParserOptions, StyleSheet};
    use lightningcss::traits::IntoOwned;

    /// Extract the media query list from the first `@media` rule in `css`.
    fn query_of(css: &str) -> MediaList<'static> {
        let sheet = StyleSheet::parse(css, ParserOptions::default()).expect("parse");
        sheet
            .rules
            .0
            .into_iter()
            .find_map(|rule| match rule {
                CssRule::Media(media) => Some(media.query.into_owned()),
                _ => None,
            })
            .expect("an @media rule")
    }

    /// True iff the `@media` query in `css` matches the given viewport.
    fn matches(css: &str, width: u32, height: u32) -> bool {
        media_list_matches(&query_of(css), width, height)
    }

    #[test]
    fn min_and_max_width() {
        assert!(matches("@media (min-width: 600px) {}", 800, 600));
        assert!(!matches("@media (min-width: 1000px) {}", 800, 600));
        assert!(!matches("@media (max-width: 400px) {}", 800, 600));
        assert!(matches("@media (max-width: 900px) {}", 800, 600));
    }

    #[test]
    fn exact_and_range_and_interval() {
        assert!(matches("@media (width: 800px) {}", 800, 600));
        assert!(!matches("@media (width: 700px) {}", 800, 600));
        assert!(matches("@media (width >= 700px) {}", 800, 600));
        assert!(matches("@media (700px < width < 900px) {}", 800, 600));
        assert!(!matches("@media (810px < width < 900px) {}", 800, 600));
    }

    #[test]
    fn and_or_not_and_media_type() {
        assert!(matches(
            "@media (min-width: 600px) and (max-width: 900px) {}",
            800,
            600
        ));
        assert!(matches(
            "@media (max-width: 100px), (min-width: 600px) {}",
            800,
            600
        ));
        assert!(matches("@media screen and (min-width: 600px) {}", 800, 600));
        assert!(!matches("@media print {}", 800, 600));
        assert!(!matches("@media not screen {}", 800, 600));
        assert!(matches("@media not print {}", 800, 600));
    }

    #[test]
    fn orientation_and_em_units() {
        assert!(matches("@media (orientation: landscape) {}", 800, 600));
        assert!(!matches("@media (orientation: portrait) {}", 800, 600));
        assert!(matches("@media (orientation: portrait) {}", 600, 800));
        // 40em == 640px at the initial 16px font size.
        assert!(matches("@media (min-width: 40em) {}", 800, 600));
        assert!(!matches("@media (min-width: 40em) {}", 600, 600));
    }

    #[test]
    fn discrete_features_use_desktop_defaults() {
        assert!(matches("@media (hover: hover) {}", 800, 600));
        assert!(!matches("@media (hover: none) {}", 800, 600));
        assert!(matches("@media (pointer: fine) {}", 800, 600));
        assert!(matches("@media (prefers-color-scheme: light) {}", 800, 600));
        assert!(!matches("@media (prefers-color-scheme: dark) {}", 800, 600));
    }
}
