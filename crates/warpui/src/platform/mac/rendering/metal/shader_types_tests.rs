use std::mem::{align_of, offset_of, size_of};

use super::{PerGlyphUniforms, PerRectUniforms, Uniforms};

#[test]
fn uniforms_layout_matches_metal_abi() {
    assert_eq!(size_of::<Uniforms>(), 8);
    assert_eq!(align_of::<Uniforms>(), 8);
    assert_eq!(offset_of!(Uniforms, viewport_size), 0);
}

#[test]
fn per_rect_uniforms_layout_matches_metal_abi() {
    assert_eq!(size_of::<PerRectUniforms>(), 224);
    assert_eq!(align_of::<PerRectUniforms>(), 16);
    assert_eq!(offset_of!(PerRectUniforms, origin), 0);
    assert_eq!(offset_of!(PerRectUniforms, size), 8);
    assert_eq!(offset_of!(PerRectUniforms, corner_radius_top_left), 16);
    assert_eq!(offset_of!(PerRectUniforms, corner_radius_top_right), 20);
    assert_eq!(offset_of!(PerRectUniforms, corner_radius_bottom_left), 24);
    assert_eq!(offset_of!(PerRectUniforms, corner_radius_bottom_right), 28);
    assert_eq!(offset_of!(PerRectUniforms, border_top), 32);
    assert_eq!(offset_of!(PerRectUniforms, border_right), 36);
    assert_eq!(offset_of!(PerRectUniforms, border_bottom), 40);
    assert_eq!(offset_of!(PerRectUniforms, border_left), 44);
    assert_eq!(offset_of!(PerRectUniforms, background_start), 48);
    assert_eq!(offset_of!(PerRectUniforms, background_end), 56);
    assert_eq!(offset_of!(PerRectUniforms, background_start_color), 64);
    assert_eq!(offset_of!(PerRectUniforms, background_end_color), 80);
    assert_eq!(offset_of!(PerRectUniforms, border_start), 96);
    assert_eq!(offset_of!(PerRectUniforms, border_end), 104);
    assert_eq!(offset_of!(PerRectUniforms, border_start_color), 112);
    assert_eq!(offset_of!(PerRectUniforms, border_end_color), 128);
    assert_eq!(offset_of!(PerRectUniforms, icon_color), 144);
    assert_eq!(offset_of!(PerRectUniforms, is_icon), 160);
    assert_eq!(offset_of!(PerRectUniforms, drop_shadow_offsets), 168);
    assert_eq!(offset_of!(PerRectUniforms, drop_shadow_color), 176);
    assert_eq!(offset_of!(PerRectUniforms, drop_shadow_sigma), 192);
    assert_eq!(offset_of!(PerRectUniforms, drop_shadow_padding_factor), 196);
    assert_eq!(offset_of!(PerRectUniforms, dash_length), 200);
    assert_eq!(offset_of!(PerRectUniforms, gap_lengths), 208);
}

#[test]
fn per_glyph_uniforms_layout_matches_metal_abi() {
    assert_eq!(size_of::<PerGlyphUniforms>(), 80);
    assert_eq!(align_of::<PerGlyphUniforms>(), 16);
    assert_eq!(offset_of!(PerGlyphUniforms, origin), 0);
    assert_eq!(offset_of!(PerGlyphUniforms, size), 8);
    assert_eq!(offset_of!(PerGlyphUniforms, uv_left), 16);
    assert_eq!(offset_of!(PerGlyphUniforms, uv_top), 20);
    assert_eq!(offset_of!(PerGlyphUniforms, uv_width), 24);
    assert_eq!(offset_of!(PerGlyphUniforms, uv_height), 28);
    assert_eq!(offset_of!(PerGlyphUniforms, fade_start), 32);
    assert_eq!(offset_of!(PerGlyphUniforms, fade_end), 36);
    assert_eq!(offset_of!(PerGlyphUniforms, color), 48);
    assert_eq!(offset_of!(PerGlyphUniforms, is_emoji), 64);
}
