//! Streaming CSS parser using lightningcss.
//!
//! Uses rayon for CPU-bound parsing work, designed to be driven by tokio for I/O.
//! Each chunk is processed asynchronously: tokio sends to rayon, awaits completion,
//! then proceeds to the next chunk.

use lasso::ThreadedRodeo;
use lightningcss::declaration::DeclarationBlock;
use lightningcss::properties::Property;
use lightningcss::properties::custom::CustomPropertyName;
use lightningcss::rules::CssRule;
use lightningcss::rules::supports::SupportsCondition;
use lightningcss::selector::SelectorList;
use lightningcss::stylesheet::{ParserOptions, StyleSheet};
use lightningcss::traits::IntoOwned;
use rewrite_core::rayon_dispatch;
use std::sync::Arc;

use lightningcss::properties::PropertyId;

/// Owned properties extracted from a declaration block.
#[derive(Debug, Clone, Default)]
pub struct Properties {
    pub normal: Vec<Property<'static>>,
    pub important: Vec<Property<'static>>,
}

impl Properties {
    /// Check if this property set contains a property with the given ID.
    pub fn has_property(&self, id: &PropertyId<'static>) -> bool {
        self.normal.iter().any(|p| p.property_id() == *id)
            || self.important.iter().any(|p| p.property_id() == *id)
    }

    /// Check if this property set contains an important property with the given ID.
    pub fn has_important(&self, id: &PropertyId<'static>) -> bool {
        self.important.iter().any(|p| p.property_id() == *id)
    }
}

impl From<DeclarationBlock<'_>> for Properties {
    fn from(decls: DeclarationBlock<'_>) -> Self {
        Self {
            normal: expand_shorthands(decls.declarations),
            important: expand_shorthands(decls.important_declarations),
        }
    }
}

/// Expand shorthand properties into their longhand equivalents.
/// Properties that aren't shorthands are kept as-is.
fn expand_shorthands(props: Vec<Property<'_>>) -> Vec<Property<'static>> {
    let mut result = Vec::with_capacity(props.len());
    for prop in props {
        let owned = prop.into_owned();

        // A value containing `var()` (or otherwise unparsed) can't be split into
        // longhands until the variables are substituted, so keep it whole; the
        // styler resolves and expands it after the cascade.
        if matches!(owned, Property::Unparsed(_)) {
            result.push(owned);
            continue;
        }

        let prop_id = owned.property_id();

        if let Some(longhands) = prop_id.longhands() {
            for longhand_id in &longhands {
                if let Some(longhand) = owned.longhand(longhand_id) {
                    result.push(longhand.into_owned());
                }
            }
        } else {
            result.push(owned);
        }
    }
    result
}

/// A parsed CSS rule with owned data.
#[derive(Debug, Clone)]
pub enum ParsedRule {
    /// A stylesheet rule with selectors.
    Stylesheet {
        selectors: SelectorList<'static>,
        properties: Properties,
        /// The `@media` condition(s) this rule is nested inside, if any (the
        /// AND of all enclosing `@media` blocks, collapsed into one list). When
        /// `None` the rule always applies. When `Some`, the rule is live only
        /// while the list matches the *current* viewport — so a resize can flip
        /// it on/off. Evaluated at parse time for the initial cascade and again
        /// on resize via [`crate::Styler::reevaluate_media`].
        media: Option<std::sync::Arc<lightningcss::media_query::MediaList<'static>>>,
        /// Cascade origin. `Author` for all author sheets/inline styles (the
        /// default from the parser); the UA sheet loader retags its rules
        /// `UserAgent` via [`ParsedRule::with_ua_origin`] so author rules win
        /// the cascade regardless of UA selector specificity.
        origin: rewrite_core::Origin,
    },
    /// An inline style rule targeting a specific node.
    Inline {
        node_id: rewrite_core::NodeId,
        properties: Properties,
    },
    /// A `@keyframes` rule. Not a style rule at all: the styler registers it
    /// with its [`crate::animation::Animator`] instead of the cascade (it never
    /// matches a node, carries no properties, and has zero specificity).
    Keyframes {
        /// The animation name (`@keyframes NAME`).
        name: String,
        /// The parsed frames, sorted by offset.
        frames: crate::animation::Keyframes,
    },
}

/// The empty property set returned for rule variants that carry no
/// declarations (`@keyframes`).
static EMPTY_PROPERTIES: Properties = Properties {
    normal: Vec::new(),
    important: Vec::new(),
};

impl ParsedRule {
    /// Check if this rule applies to the given node.
    pub fn matches(&self, node_id: rewrite_core::NodeId, tree: &rewrite_html::DomTree) -> bool {
        match self {
            Self::Stylesheet { selectors, .. } => {
                crate::matches_selector_list(tree, node_id, selectors)
            }
            Self::Inline {
                node_id: target, ..
            } => *target == node_id,
            Self::Keyframes { .. } => false,
        }
    }

    /// Whether any selector in this rule has a combinator (descendant, child,
    /// or sibling) — i.e. its match depends on nodes other than the subject.
    /// Rules without one are fully decided by the subject node alone, so a node
    /// never needs re-matching against them once it has been styled.
    pub fn has_combinator(&self) -> bool {
        match self {
            Self::Stylesheet { selectors, .. } => selectors.0.iter().any(|sel| {
                sel.iter_raw_match_order()
                    .any(|c| matches!(c, lightningcss::selector::Component::Combinator(_)))
            }),
            Self::Inline { .. } | Self::Keyframes { .. } => false,
        }
    }

    /// The `@media` list gating this rule, if any (see the `media` field). A
    /// rule with `None` is unconditional; a rule with `Some(list)` is live only
    /// while `list` matches the current viewport.
    #[must_use]
    pub fn media(&self) -> Option<&lightningcss::media_query::MediaList<'static>> {
        match self {
            Self::Stylesheet { media, .. } => media.as_deref(),
            Self::Inline { .. } | Self::Keyframes { .. } => None,
        }
    }

    /// Whether this rule's `@media` gate matches the given viewport (always true
    /// for an unconditional rule). Combined with selector matching to decide
    /// whether the rule contributes to a node's cascade at this viewport.
    #[must_use]
    pub fn media_matches(&self, viewport_width: u32, viewport_height: u32) -> bool {
        self.media().is_none_or(|list| {
            crate::media::media_list_matches(list, viewport_width, viewport_height)
        })
    }

    /// Get the properties for this rule.
    pub fn properties(&self) -> &Properties {
        match self {
            Self::Stylesheet { properties, .. } | Self::Inline { properties, .. } => properties,
            Self::Keyframes { .. } => &EMPTY_PROPERTIES,
        }
    }

    /// Get the base specificity for this rule (without importance flag), tagged
    /// with the rule's cascade origin so UA rules rank below author rules.
    pub fn specificity(&self) -> rewrite_core::Specificity {
        match self {
            Self::Stylesheet {
                selectors, origin, ..
            } => {
                let spec = selectors
                    .0
                    .iter()
                    .map(|s| s.specificity())
                    .max()
                    .unwrap_or(0);
                let ids = (spec >> 20) & 0x3FF;
                let classes = (spec >> 10) & 0x3FF;
                let elements = spec & 0x3FF;
                rewrite_core::Specificity::new(ids, classes, elements).with_origin(*origin)
            }
            Self::Inline { .. } => rewrite_core::Specificity::INLINE,
            Self::Keyframes { .. } => rewrite_core::Specificity::ZERO,
        }
    }

    /// Retag a stylesheet rule as user-agent origin (used by the UA sheet
    /// loader). No-op for inline/keyframes rules.
    #[must_use]
    pub fn with_ua_origin(mut self) -> Self {
        if let Self::Stylesheet { origin, .. } = &mut self {
            *origin = rewrite_core::Origin::UserAgent;
        }
        self
    }
}

/// Streaming CSS parser that uses rayon for parsing.
///
/// Call `push_chunk` to add CSS text (awaits until rayon finishes parsing),
/// then `finish` when done.
pub struct CssParser<F> {
    buffer: String,
    callback: Arc<F>,
    /// Called with the raw url of each `@import` rule encountered, in source
    /// order. Defaults to a no-op; set via [`CssParser::with_imports`].
    import_callback: Arc<dyn Fn(String) + Send + Sync>,
    /// Called with each `@font-face` rule encountered, in source order.
    /// Defaults to a no-op; set via [`CssParser::with_callbacks`].
    font_face_callback: Arc<dyn Fn(crate::font_face::FontFaceRule) + Send + Sync>,
    /// Viewport size (CSS px) used to evaluate `@media` queries at parse time.
    viewport: (u32, u32),
    #[allow(dead_code)]
    interner: Arc<ThreadedRodeo>,
}

impl<F: Fn(ParsedRule) + Send + Sync + 'static> CssParser<F> {
    /// Create a new CSS parser with the given rule callback (imports ignored).
    ///
    /// `viewport` is the `(width, height)` in CSS pixels used to evaluate
    /// `@media` queries.
    pub fn new(callback: F, interner: Arc<ThreadedRodeo>, viewport: (u32, u32)) -> Self {
        Self::with_imports(callback, |_url| {}, interner, viewport)
    }

    /// Create a CSS parser that also reports `@import` urls to `import_callback`.
    ///
    /// `viewport` is the `(width, height)` in CSS pixels used to evaluate
    /// `@media` queries.
    pub fn with_imports(
        callback: F,
        import_callback: impl Fn(String) + Send + Sync + 'static,
        interner: Arc<ThreadedRodeo>,
        viewport: (u32, u32),
    ) -> Self {
        Self::with_callbacks(callback, import_callback, |_face| {}, interner, viewport)
    }

    /// Create a CSS parser that reports both `@import` urls and `@font-face`
    /// rules to their respective callbacks (in source order).
    ///
    /// `viewport` is the `(width, height)` in CSS pixels used to evaluate
    /// `@media` queries.
    pub fn with_callbacks(
        callback: F,
        import_callback: impl Fn(String) + Send + Sync + 'static,
        font_face_callback: impl Fn(crate::font_face::FontFaceRule) + Send + Sync + 'static,
        interner: Arc<ThreadedRodeo>,
        viewport: (u32, u32),
    ) -> Self {
        Self {
            buffer: String::new(),
            callback: Arc::new(callback),
            import_callback: Arc::new(import_callback),
            font_face_callback: Arc::new(font_face_callback),
            viewport,
            interner,
        }
    }

    /// Add a chunk of CSS text and parse on rayon. Awaits until parsing completes.
    pub async fn push_chunk(&mut self, chunk: &str) {
        self.buffer.push_str(chunk);

        // Take ownership of buffer, get it back after parsing (avoids clone)
        let mut buffer = std::mem::take(&mut self.buffer);
        let callback = self.callback.clone();
        let import_callback = self.import_callback.clone();
        let font_face_callback = self.font_face_callback.clone();
        let viewport = self.viewport;

        self.buffer = rayon_dispatch(move || {
            let consumed = parse_and_emit(
                &buffer,
                callback.as_ref(),
                import_callback.as_ref(),
                font_face_callback.as_ref(),
                viewport,
                true,
            );
            buffer.drain(..consumed);
            buffer
        })
        .await;
    }

    /// Finish parsing, processing any remaining CSS in the buffer.
    pub async fn finish(self) {
        if self.buffer.is_empty() {
            return;
        }

        let buffer = self.buffer;
        let callback = self.callback.clone();
        let import_callback = self.import_callback.clone();
        let font_face_callback = self.font_face_callback.clone();
        let viewport = self.viewport;

        rayon_dispatch(move || {
            parse_and_emit(
                &buffer,
                callback.as_ref(),
                import_callback.as_ref(),
                font_face_callback.as_ref(),
                viewport,
                false,
            );
        })
        .await;
    }
}

/// Parse a standalone selector string (e.g. from `querySelector`) into an owned
/// [`SelectorList`], by wrapping it in an empty rule and parsing.
///
/// Returns `None` if the selector is invalid or empty. This lets callers reuse
/// the full selector matcher ([`crate::matches_selector_list`]) for arbitrary
/// selectors rather than re-implementing a parser.
pub fn parse_selector_list(selector: &str) -> Option<SelectorList<'static>> {
    let css = format!("{selector} {{}}");
    let stylesheet = StyleSheet::parse(&css, ParserOptions::default()).ok()?;
    stylesheet.rules.0.into_iter().find_map(|rule| match rule {
        CssRule::Style(style_rule) => Some(style_rule.selectors.into_owned()),
        _ => None,
    })
}

/// The fully-parsed output of a single author stylesheet: its cascade rules in
/// source order, plus the side-channel `@import` urls and `@font-face` rules it
/// declared. Produced by [`parse_stylesheet_collect`] so a batch of sheets can
/// be parsed in parallel and then drained back into the cascade in source order.
#[derive(Clone)]
pub struct ParsedSheet {
    pub rules: Vec<ParsedRule>,
    pub imports: Vec<String>,
    pub font_faces: Vec<crate::font_face::FontFaceRule>,
}

/// Parse one author stylesheet in full (no streaming) and collect its output.
///
/// This performs the exact same work as the streaming path's `parse_and_emit`
/// (lightningcss parse + `collect_rules` flattening), but buffers the results
/// instead of invoking callbacks, so many sheets can be parsed concurrently on
/// the rayon pool and then fed into the shared cascade sink in source order.
/// Pure CPU work — safe to call from a rayon worker.
pub fn parse_stylesheet_collect(css_text: &str, viewport: (u32, u32)) -> ParsedSheet {
    let options = ParserOptions {
        error_recovery: true,
        ..Default::default()
    };
    let Ok(stylesheet) = StyleSheet::parse(css_text, options) else {
        return ParsedSheet {
            rules: Vec::new(),
            imports: Vec::new(),
            font_faces: Vec::new(),
        };
    };

    let imports = std::cell::RefCell::new(Vec::new());
    let font_faces = std::cell::RefCell::new(Vec::new());
    let mut rules = Vec::new();
    let mut last_line_col = None;
    {
        let import_cb = |u: String| imports.borrow_mut().push(u);
        let face_cb = |f: crate::font_face::FontFaceRule| font_faces.borrow_mut().push(f);
        collect_rules(
            stylesheet.rules.0,
            &|_r: ParsedRule| {},
            &import_cb,
            &face_cb,
            viewport,
            None,
            false,
            &mut rules,
            &mut last_line_col,
        );
    }
    ParsedSheet {
        rules,
        imports: imports.into_inner(),
        font_faces: font_faces.into_inner(),
    }
}

/// Parse CSS text and invoke callback for each rule. Returns bytes consumed.
///
/// `@media` blocks are evaluated against `viewport` (CSS px) and, when matching,
/// contribute their nested rules in source order; `@supports` blocks are
/// evaluated against the set of declarations lightningcss can parse. Both may
/// nest, and are flattened here so the cascade only ever sees plain style rules.
fn parse_and_emit<F: Fn(ParsedRule)>(
    css_text: &str,
    callback: &F,
    import_callback: &dyn Fn(String),
    font_face_callback: &dyn Fn(crate::font_face::FontFaceRule),
    viewport: (u32, u32),
    error_recovery: bool,
) -> usize {
    let options = ParserOptions {
        error_recovery,
        ..Default::default()
    };

    let Ok(stylesheet) = StyleSheet::parse(css_text, options) else {
        return 0;
    };

    let mut rules = Vec::new();
    let mut last_line_col = None;
    collect_rules(
        stylesheet.rules.0,
        callback,
        import_callback,
        font_face_callback,
        viewport,
        None,
        false,
        &mut rules,
        &mut last_line_col,
    );

    // Invoke callbacks
    for rule in rules {
        callback(rule);
    }

    // Calculate bytes consumed
    last_line_col
        .map(|(line, column)| line_col_to_byte(css_text, line, column))
        .unwrap_or(0)
}

/// Recursively flatten a rule list into [`ParsedRule`]s, descending into
/// matching `@media`/`@supports` blocks. `last_line_col` tracks the source
/// position of the last top-level construct for the streaming byte cursor.
fn collect_rules<F: Fn(ParsedRule)>(
    rule_list: Vec<CssRule<'_>>,
    callback: &F,
    import_callback: &dyn Fn(String),
    font_face_callback: &dyn Fn(crate::font_face::FontFaceRule),
    viewport: (u32, u32),
    // The `@media` list this rule list is nested inside (the innermost enclosing
    // `@media` block), or `None` at top level. Rules are *tagged* with it rather
    // than dropped when it doesn't match, so a later resize can re-evaluate it.
    media: Option<&std::sync::Arc<lightningcss::media_query::MediaList<'static>>>,
    // Whether this rule list is nested inside an `@layer` block. Layered author
    // rules rank below unlayered ones in the cascade (CSS Cascade L5).
    layered: bool,
    out: &mut Vec<ParsedRule>,
    last_line_col: &mut Option<(u32, u32)>,
) {
    use lightningcss::traits::IntoOwned;
    let author_origin = if layered {
        rewrite_core::Origin::AuthorLayer
    } else {
        rewrite_core::Origin::Author
    };
    for rule in rule_list {
        match rule {
            CssRule::Style(style_rule) => {
                *last_line_col = Some((style_rule.loc.line, style_rule.loc.column));
                out.push(ParsedRule::Stylesheet {
                    selectors: style_rule.selectors.into_owned(),
                    properties: style_rule.declarations.into(),
                    media: media.cloned(),
                    origin: author_origin,
                });
            }
            CssRule::Import(import_rule) => {
                import_callback(import_rule.url.as_ref().to_owned());
            }
            CssRule::Media(media_rule) => {
                *last_line_col = Some((media_rule.loc.line, media_rule.loc.column));
                // Always descend. Nested `@media` blocks combine as a logical
                // AND; the common case is a single (un-nested) block, so an
                // inner block without an outer one just carries its own list.
                // Deeply-nested media (rare) currently keeps only the innermost
                // list — an AND-collapse of arbitrary nesting is a TODO — which
                // is correct for the ubiquitous single-level `@media` and the
                // only shape our fixtures/real pages hit. Rules are tagged with
                // the media list (not dropped) so a later resize re-evaluates it.
                let inner = std::sync::Arc::new(media_rule.query.clone().into_owned());
                collect_rules(
                    media_rule.rules.0,
                    callback,
                    import_callback,
                    font_face_callback,
                    viewport,
                    Some(&inner),
                    layered,
                    out,
                    last_line_col,
                );
            }
            CssRule::Keyframes(kf_rule) => {
                *last_line_col = Some((kf_rule.loc.line, kf_rule.loc.column));
                out.push(parse_keyframes_rule(&kf_rule));
            }
            CssRule::Supports(supports_rule) => {
                *last_line_col = Some((supports_rule.loc.line, supports_rule.loc.column));
                if supports_matches(&supports_rule.condition) {
                    collect_rules(
                        supports_rule.rules.0,
                        callback,
                        import_callback,
                        font_face_callback,
                        viewport,
                        media,
                        layered,
                        out,
                        last_line_col,
                    );
                }
            }
            CssRule::FontFace(font_face_rule) => {
                *last_line_col = Some((font_face_rule.loc.line, font_face_rule.loc.column));
                if let Some(parsed) = crate::font_face::FontFaceRule::from_lightningcss(&font_face_rule) {
                    font_face_callback(parsed);
                }
            }
            // `@layer name { … }`: descend and collect inner rules, tagged as
            // layered (lower cascade priority than unlayered author rules).
            // Design systems (Tailwind/Next.js/Stripe hds) put most author CSS
            // inside `@layer` — dropping it left thousands of elements unstyled.
            // `@layer a, b;` (a bare statement) only declares order, no rules.
            CssRule::LayerBlock(layer_rule) => {
                *last_line_col = Some((layer_rule.loc.line, layer_rule.loc.column));
                collect_rules(
                    layer_rule.rules.0,
                    callback,
                    import_callback,
                    font_face_callback,
                    viewport,
                    media,
                    true,
                    out,
                    last_line_col,
                );
            }
            _ => {}
        }
    }
}

/// Convert a lightningcss `@keyframes` rule into a [`ParsedRule::Keyframes`]:
/// each keyframe's declarations are longhand-expanded (via [`Properties`]) and
/// fanned out to one [`crate::animation::Frame`] per selector offset, sorted
/// ascending. `!important` is ignored inside keyframes per spec.
fn parse_keyframes_rule(rule: &lightningcss::rules::keyframes::KeyframesRule<'_>) -> ParsedRule {
    use lightningcss::rules::keyframes::{KeyframeSelector, KeyframesName};
    let name = match &rule.name {
        KeyframesName::Ident(ident) => ident.0.to_string(),
        KeyframesName::Custom(s) => s.to_string(),
    };
    let mut frames: Vec<crate::animation::Frame> = Vec::new();
    for keyframe in &rule.keyframes {
        let props: Properties = keyframe.declarations.clone().into();
        for selector in &keyframe.selectors {
            let offset = match selector {
                KeyframeSelector::From => 0.0,
                KeyframeSelector::To => 1.0,
                KeyframeSelector::Percentage(pct) => pct.0,
                KeyframeSelector::TimelineRangePercentage(_) => continue,
            };
            // Per spec, `!important` declarations are dropped in keyframes.
            frames.push(crate::animation::Frame {
                offset: offset.clamp(0.0, 1.0),
                props: props.normal.clone(),
            });
        }
    }
    frames.sort_by(|a, b| a.offset.total_cmp(&b.offset));
    ParsedRule::Keyframes {
        name,
        frames: crate::animation::Keyframes { frames },
    }
}

/// Evaluate an `@supports` condition: a declaration is supported when
/// lightningcss can parse its value for the property (custom properties always
/// support; unknown properties never do); `and`/`or`/`not` combine as usual,
/// and bare `selector(...)` queries are assumed supported.
fn supports_matches(condition: &SupportsCondition<'_>) -> bool {
    match condition {
        SupportsCondition::Not(inner) => !supports_matches(inner),
        SupportsCondition::And(conditions) => conditions.iter().all(supports_matches),
        SupportsCondition::Or(conditions) => conditions.iter().any(supports_matches),
        SupportsCondition::Declaration { property_id, value } => {
            declaration_supported(property_id, value.as_ref())
        }
        SupportsCondition::Selector(_) => true,
        SupportsCondition::Unknown(_) => false,
    }
}

/// Whether a `property: value` declaration is supported.
fn declaration_supported(property_id: &PropertyId<'_>, value: &str) -> bool {
    match property_id {
        // `--custom` properties are always supported; unknown property names
        // (parsed as a non-dashed "custom" id) are not.
        PropertyId::Custom(CustomPropertyName::Custom(_)) => true,
        PropertyId::Custom(CustomPropertyName::Unknown(_)) => false,
        // A known property is supported only if its value parses *validly*.
        // lightningcss is lenient — an unrecognized value parses to
        // `Property::Unparsed` (Ok) rather than erroring — so an `Unparsed`
        // result means "not supported", matching `CSS.supports()`.
        known => matches!(
            Property::parse_string(known.clone(), value, ParserOptions::default()),
            Ok(parsed) if !matches!(parsed, Property::Unparsed(_))
        ),
    }
}

fn line_col_to_byte(s: &str, line: u32, col: u32) -> usize {
    let mut current_line = 0u32;
    let mut current_col = 1u32;

    for (i, c) in s.char_indices() {
        if current_line == line && current_col == col {
            return i;
        }

        if c == '\n' {
            current_line += 1;
            current_col = 1;
        } else {
            current_col += c.len_utf16() as u32;
        }
    }

    s.len()
}
