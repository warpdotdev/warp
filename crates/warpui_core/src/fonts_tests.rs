use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, anyhow};
use pathfinder_geometry::rect::RectI;
use pathfinder_geometry::vector::{Vector2F, Vector2I, vec2i};

use super::*;
use crate::platform::{self, TextLayoutSystem};

#[test]
fn test_subpixel_alignment_computation() {
    {
        // Default case - a non-fractional offset should have an alignment
        // value of zero.
        let pos = vec2f(0., 0.);
        let alignment = SubpixelAlignment::new(pos);
        assert_eq!(alignment.0, 0);
    }
    {
        // 0.1 rounds down to 0 (not up to 0.33 -> 1)
        let pos = vec2f(0.1, 0.);
        let alignment = SubpixelAlignment::new(pos);
        assert_eq!(alignment.0, 0);
    }
    {
        // y-position doesn't affect computation
        let pos = vec2f(0.1, 0.33);
        let alignment = SubpixelAlignment::new(pos);
        assert_eq!(alignment.0, 0);
    }
    {
        // 0.2 rounds up to 0.33 -> 1
        let pos = vec2f(0.2, 0.);
        let alignment = SubpixelAlignment::new(pos);
        assert_eq!(alignment.0, 1);
    }
    {
        // 0.66 doesn't round, and converts to 2
        let pos = vec2f(0.66, 0.);
        let alignment = SubpixelAlignment::new(pos);
        assert_eq!(alignment.0, 2);
    }
    {
        // 0.9 rounds up to 1.0 -> 0
        let pos = vec2f(0.9, 0.);
        let alignment = SubpixelAlignment::new(pos);
        assert_eq!(alignment.0, 0);
    }
}

struct EmWidthFontDB {
    bounds: Option<RectI>,
    advance: Option<Vector2I>,
}

impl EmWidthFontDB {
    fn cache(bounds: Option<RectI>, advance: Option<Vector2I>) -> Cache {
        Cache::new(Box::new(Self { bounds, advance }))
    }
}

impl platform::FontDB for EmWidthFontDB {
    fn load_from_bytes(&mut self, _name: &str, _bytes: Vec<Vec<u8>>) -> Result<FamilyId> {
        unimplemented!()
    }

    #[cfg(not(target_family = "wasm"))]
    fn load_from_system(&mut self, _font_family: &str) -> Result<FamilyId> {
        unimplemented!()
    }

    #[cfg(not(target_family = "wasm"))]
    fn load_all_system_fonts(
        &self,
    ) -> futures::future::BoxFuture<'static, Box<dyn platform::LoadedSystemFonts>> {
        unimplemented!()
    }

    #[cfg(not(target_family = "wasm"))]
    fn process_loaded_system_fonts(
        &mut self,
        _loaded_system_fonts: Box<dyn platform::LoadedSystemFonts>,
    ) -> Vec<(Option<FamilyId>, FontInfo)> {
        unimplemented!()
    }

    fn fallback_fonts(&self, _ch: char, _font_id: FontId) -> Vec<FontId> {
        unimplemented!()
    }

    fn select_font(&self, _family_id: FamilyId, _properties: Properties) -> FontId {
        FontId(0)
    }

    fn font_metrics(&self, _font_id: FontId) -> Metrics {
        Metrics {
            units_per_em: 16,
            ascent: 12,
            descent: -4,
            line_gap: 0,
        }
    }

    fn glyph_advance(&self, _font_id: FontId, _glyph_id: GlyphId) -> Result<Vector2I> {
        self.advance.ok_or_else(|| anyhow!("No advance for glyph"))
    }

    fn load_family_name_from_id(&self, _id: FamilyId) -> Option<String> {
        unimplemented!()
    }

    fn glyph_raster_bounds(
        &self,
        _font_id: FontId,
        _size: f32,
        _glyph_id: GlyphId,
        _scale: Vector2F,
        _glyph_config: &crate::rendering::GlyphConfig,
    ) -> Result<RectI> {
        unimplemented!()
    }

    fn glyph_typographic_bounds(&self, _font_id: FontId, glyph_id: GlyphId) -> Result<RectI> {
        self.bounds
            .ok_or_else(|| anyhow!("No bounding box for glyph id {glyph_id}"))
    }

    fn rasterize_glyph(
        &self,
        _font_id: FontId,
        _size: f32,
        _glyph_id: GlyphId,
        _scale: Vector2F,
        _subpixel_alignment: SubpixelAlignment,
        _glyph_config: &crate::rendering::GlyphConfig,
        _format: canvas::RasterFormat,
    ) -> Result<RasterizedGlyph> {
        unimplemented!()
    }

    fn glyph_for_char(&self, _font_id: FontId, _char: char) -> Option<GlyphId> {
        Some(0)
    }

    fn family_id_for_name(&self, _name: &str) -> Option<FamilyId> {
        unimplemented!()
    }

    fn text_layout_system(&self) -> &dyn TextLayoutSystem {
        unimplemented!()
    }
}

#[test]
fn em_width_uses_typographic_bounds_width_when_available() {
    let cache = EmWidthFontDB::cache(
        Some(RectI::new(vec2i(0, 0), vec2i(10, 12))),
        Some(vec2i(20, 0)),
    );

    assert_eq!(cache.em_width(FamilyId(0), 16.0), 10.0);
}

#[test]
fn em_width_uses_horizontal_advance_when_typographic_bounds_are_missing() {
    let cache = EmWidthFontDB::cache(None, Some(vec2i(20, 0)));

    assert_eq!(cache.em_width(FamilyId(0), 16.0), 20.0);
}

#[test]
fn em_width_does_not_panic_when_bounds_and_advance_are_missing() {
    let cache = EmWidthFontDB::cache(None, None);

    assert_eq!(cache.em_width(FamilyId(0), 16.0), 16.0);
}

#[test]
fn em_width_falls_back_when_horizontal_advance_is_zero() {
    let cache = EmWidthFontDB::cache(None, Some(vec2i(0, 0)));

    assert_eq!(cache.em_width(FamilyId(0), 16.0), 16.0);
}

const PAUSE: char = '\u{23F8}';
const TERMINAL_FONT: FontId = FontId(0);
const MONOCHROME_SYMBOL_FONT: FontId = FontId(1);
const COLOR_EMOJI_FONT: FontId = FontId(2);
const UNRELATED_FONT: FontId = FontId(3);

/// A font DB where only some fonts have a glyph for each character, used to check how
/// [`Cache::glyph_for_char_in_text_presentation`] picks a font.
struct PresentationFontDB {
    /// The fonts that have a glyph for each character. The glyph ID is the font's index plus 100.
    coverage: HashMap<char, Vec<FontId>>,
    /// What the platform offers for text (monochrome) presentation.
    text_presentation_fonts: Vec<FontId>,
    /// What ordinary fallback offers, emoji fonts included.
    fallbacks: Vec<FontId>,
    text_presentation_font_calls: Arc<AtomicUsize>,
}

impl PresentationFontDB {
    fn cache(
        coverage: &[(char, &[FontId])],
        text_presentation_fonts: &[FontId],
        fallbacks: &[FontId],
    ) -> (Cache, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let font_db = Self {
            coverage: coverage
                .iter()
                .map(|(ch, fonts)| (*ch, fonts.to_vec()))
                .collect(),
            text_presentation_fonts: text_presentation_fonts.to_vec(),
            fallbacks: fallbacks.to_vec(),
            text_presentation_font_calls: calls.clone(),
        };
        (Cache::new(Box::new(font_db)), calls)
    }
}

fn glyph_in(font: FontId) -> (GlyphId, FontId) {
    (font.0 as GlyphId + 100, font)
}

impl platform::FontDB for PresentationFontDB {
    fn load_from_bytes(&mut self, _name: &str, _bytes: Vec<Vec<u8>>) -> Result<FamilyId> {
        unimplemented!()
    }

    #[cfg(not(target_family = "wasm"))]
    fn load_from_system(&mut self, _font_family: &str) -> Result<FamilyId> {
        unimplemented!()
    }

    #[cfg(not(target_family = "wasm"))]
    fn load_all_system_fonts(
        &self,
    ) -> futures::future::BoxFuture<'static, Box<dyn platform::LoadedSystemFonts>> {
        unimplemented!()
    }

    #[cfg(not(target_family = "wasm"))]
    fn process_loaded_system_fonts(
        &mut self,
        _loaded_system_fonts: Box<dyn platform::LoadedSystemFonts>,
    ) -> Vec<(Option<FamilyId>, FontInfo)> {
        unimplemented!()
    }

    fn fallback_fonts(&self, _ch: char, _font_id: FontId) -> Vec<FontId> {
        self.fallbacks.clone()
    }

    fn text_presentation_fonts(&self, _character: char, _font_id: FontId) -> Vec<FontId> {
        self.text_presentation_font_calls
            .fetch_add(1, Ordering::SeqCst);
        self.text_presentation_fonts.clone()
    }

    fn select_font(&self, _family_id: FamilyId, _properties: Properties) -> FontId {
        TERMINAL_FONT
    }

    fn font_metrics(&self, _font_id: FontId) -> Metrics {
        unimplemented!()
    }

    fn glyph_advance(&self, _font_id: FontId, _glyph_id: GlyphId) -> Result<Vector2I> {
        unimplemented!()
    }

    fn load_family_name_from_id(&self, _id: FamilyId) -> Option<String> {
        unimplemented!()
    }

    fn glyph_raster_bounds(
        &self,
        _font_id: FontId,
        _size: f32,
        _glyph_id: GlyphId,
        _scale: Vector2F,
        _glyph_config: &crate::rendering::GlyphConfig,
    ) -> Result<RectI> {
        unimplemented!()
    }

    fn glyph_typographic_bounds(&self, _font_id: FontId, _glyph_id: GlyphId) -> Result<RectI> {
        unimplemented!()
    }

    fn rasterize_glyph(
        &self,
        _font_id: FontId,
        _size: f32,
        _glyph_id: GlyphId,
        _scale: Vector2F,
        _subpixel_alignment: SubpixelAlignment,
        _glyph_config: &crate::rendering::GlyphConfig,
        _format: canvas::RasterFormat,
    ) -> Result<RasterizedGlyph> {
        unimplemented!()
    }

    fn glyph_for_char(&self, font_id: FontId, char: char) -> Option<GlyphId> {
        self.coverage
            .get(&char)
            .is_some_and(|fonts| fonts.contains(&font_id))
            .then(|| glyph_in(font_id).0)
    }

    fn family_id_for_name(&self, _name: &str) -> Option<FamilyId> {
        unimplemented!()
    }

    fn text_layout_system(&self) -> &dyn TextLayoutSystem {
        unimplemented!()
    }
}

#[test]
fn text_presentation_uses_the_requested_font_when_the_platform_offers_it() {
    let (cache, _) = PresentationFontDB::cache(
        &[(PAUSE, &[TERMINAL_FONT, MONOCHROME_SYMBOL_FONT])],
        &[TERMINAL_FONT, MONOCHROME_SYMBOL_FONT],
        &[COLOR_EMOJI_FONT],
    );

    assert_eq!(
        cache.glyph_for_char_in_text_presentation(TERMINAL_FONT, PAUSE),
        Some(glyph_in(TERMINAL_FONT))
    );
}

#[test]
fn text_presentation_skips_the_requested_font_when_the_platform_does_not_offer_it() {
    // The requested font has a glyph, but the platform leaves it out, e.g. because the glyph is
    // in color.
    let (cache, _) = PresentationFontDB::cache(
        &[(PAUSE, &[TERMINAL_FONT, MONOCHROME_SYMBOL_FONT])],
        &[MONOCHROME_SYMBOL_FONT],
        &[COLOR_EMOJI_FONT],
    );

    assert_eq!(
        cache.glyph_for_char_in_text_presentation(TERMINAL_FONT, PAUSE),
        Some(glyph_in(MONOCHROME_SYMBOL_FONT))
    );
}

#[test]
fn text_presentation_uses_the_first_monochrome_fallback_with_the_glyph() {
    let (cache, _) = PresentationFontDB::cache(
        &[(PAUSE, &[MONOCHROME_SYMBOL_FONT, COLOR_EMOJI_FONT])],
        &[UNRELATED_FONT, MONOCHROME_SYMBOL_FONT],
        &[COLOR_EMOJI_FONT],
    );

    assert_eq!(
        cache.glyph_for_char_in_text_presentation(TERMINAL_FONT, PAUSE),
        Some(glyph_in(MONOCHROME_SYMBOL_FONT))
    );
    // Ordinary lookups still follow the platform's fallback order.
    assert_eq!(
        cache.glyph_for_char(TERMINAL_FONT, PAUSE, true),
        Some(glyph_in(COLOR_EMOJI_FONT))
    );
}

#[test]
fn text_presentation_returns_none_without_a_monochrome_font() {
    let (cache, _) = PresentationFontDB::cache(
        &[(PAUSE, &[COLOR_EMOJI_FONT])],
        &[UNRELATED_FONT],
        &[COLOR_EMOJI_FONT],
    );

    assert_eq!(
        cache.glyph_for_char_in_text_presentation(TERMINAL_FONT, PAUSE),
        None
    );
    // The miss must not be cached as "no glyph" for ordinary lookups, which would stop them
    // from reaching the fallback fonts.
    assert_eq!(
        cache.glyph_for_char(TERMINAL_FONT, PAUSE, true),
        Some(glyph_in(COLOR_EMOJI_FONT))
    );
}

#[test]
fn text_presentation_lookups_are_cached() {
    let (cache, calls) = PresentationFontDB::cache(
        &[(PAUSE, &[MONOCHROME_SYMBOL_FONT])],
        &[MONOCHROME_SYMBOL_FONT],
        &[],
    );

    for _ in 0..3 {
        assert_eq!(
            cache.glyph_for_char_in_text_presentation(TERMINAL_FONT, PAUSE),
            Some(glyph_in(MONOCHROME_SYMBOL_FONT))
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
