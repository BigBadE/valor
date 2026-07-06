//! Runtime registration of web fonts (`@font-face`) into the global font
//! database.
//!
//! CSS `@font-face` maps an *arbitrary* `font-family` name to a font file whose
//! internal name-table family may be anything. To make `Family::Name("MyFont")`
//! resolve to the fetched file, we load the file into fontdb and then rewrite
//! each loaded face's family list to the CSS name (and apply the descriptor
//! weight/style), so cosmic-text's matcher selects it for that family.
//!
//! woff / woff2 containers are decompressed to raw sfnt (ttf/otf) first;
//! ttf/otf/ttc bytes are loaded as-is.

use crate::font_system::get_font_system;
use cosmic_text::fontdb::{Language, Source, Stretch, Style, Weight};
use std::sync::Arc;

/// The CSS `font-style` a registered face provides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebFontStyle {
    /// Upright.
    Normal,
    /// Italic.
    Italic,
    /// Oblique (treated like italic for matching).
    Oblique,
}

/// Sniff the container format from the leading signature bytes and, for
/// woff/woff2, decompress to raw sfnt. Returns owned sfnt bytes ready for
/// fontdb, or `None` if the format is unrecognized or decompression fails.
fn to_sfnt(bytes: Vec<u8>) -> Option<Vec<u8>> {
    if bytes.len() < 4 {
        return None;
    }
    match &bytes[0..4] {
        // 'wOFF'
        b"wOFF" => wuff::decompress_woff1(&bytes).ok(),
        // 'wOF2'
        b"wOF2" => wuff::decompress_woff2(&bytes).ok(),
        // Raw sfnt: 0x00010000 (TrueType), 'OTTO' (CFF/OpenType), 'true',
        // 'typ1', or 'ttcf' (collection). Pass through unchanged.
        [0x00, 0x01, 0x00, 0x00] => Some(bytes),
        b"OTTO" | b"true" | b"typ1" | b"ttcf" => Some(bytes),
        _ => None,
    }
}

/// Register a fetched web font's bytes under the CSS `family` name with the
/// given weight and style, so text using `font-family: family` shapes and
/// measures with this font.
///
/// `bytes` may be ttf/otf/ttc or a woff/woff2 container (decompressed here).
/// Returns `true` if at least one face was registered.
///
/// The registered face's family list is rewritten to `family` and its
/// weight/style overridden with the `@font-face` descriptor values, matching
/// CSS semantics where the descriptor — not the font's own name table —
/// determines how the face is matched.
pub fn register_web_font(
    family: &str,
    weight: u16,
    style: WebFontStyle,
    bytes: Vec<u8>,
) -> bool {
    let Some(sfnt) = to_sfnt(bytes) else {
        return false;
    };

    let font_sys = get_font_system();
    let mut guard = font_sys.lock().unwrap_or_else(|err| err.into_inner());
    let db = guard.db_mut();

    // The font database is a process-wide singleton reused across page loads
    // (and, in tests, across fixtures). Drop any faces already registered under
    // this exact CSS family name so a re-registration is deterministic rather
    // than accumulating stale faces the matcher might pick instead.
    let stale: Vec<_> = db
        .faces()
        .filter(|f| {
            f.families
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(family))
        })
        .map(|f| f.id)
        .collect();
    for id in stale {
        db.remove_face(id);
    }

    // Load the file; fontdb parses each face and returns their ids.
    let ids = db.load_font_source(Source::Binary(Arc::new(sfnt)));
    if ids.is_empty() {
        return false;
    }

    let db_style = match style {
        WebFontStyle::Normal => Style::Normal,
        WebFontStyle::Italic => Style::Italic,
        WebFontStyle::Oblique => Style::Oblique,
    };

    let mut registered = false;
    for id in ids {
        // Clone the just-parsed face info, then re-insert it under the CSS
        // family name with the descriptor weight/style. fontdb exposes face
        // info immutably, so remove + push is the supported edit path.
        let Some(mut info) = db.face(id).cloned() else {
            continue;
        };
        info.families = vec![(family.to_owned(), Language::English_UnitedStates)];
        info.weight = Weight(weight);
        info.style = db_style;
        info.stretch = Stretch::Normal;
        db.remove_face(id);
        db.push_face_info(info);
        registered = true;
    }

    if registered {
        // The measurement cache is process-wide and keyed by CSS family/weight/
        // style strings, not by the underlying font bytes. Registering (or
        // replacing) a face changes what those keys resolve to, so any cached
        // measurement taken before this point could be stale. Clearing is cheap
        // relative to a page load and keeps metrics correct.
        crate::cache::clear();
    }
    registered
}
