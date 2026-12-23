// Hand-written `#[repr(C)]` bindings matching `shaders/shader_types.h`.
// Keep field order, types, and alignment in sync with the Metal shader header;
// `shader_types_tests.rs` verifies the exact ABI layout.
#![allow(non_camel_case_types)]

use std::ffi::c_int;

pub type vector_float2 = u64;
pub type vector_float4 = u128;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct Uniforms {
    pub viewport_size: vector_float2,
}

#[repr(C, align(16))]
#[derive(Debug, Copy, Clone)]
pub struct PerRectUniforms {
    pub origin: vector_float2,
    pub size: vector_float2,
    pub corner_radius_top_left: f32,
    pub corner_radius_top_right: f32,
    pub corner_radius_bottom_left: f32,
    pub corner_radius_bottom_right: f32,
    pub border_top: f32,
    pub border_right: f32,
    pub border_bottom: f32,
    pub border_left: f32,
    pub background_start: vector_float2,
    pub background_end: vector_float2,
    pub background_start_color: vector_float4,
    pub background_end_color: vector_float4,
    pub border_start: vector_float2,
    pub border_end: vector_float2,
    pub border_start_color: vector_float4,
    pub border_end_color: vector_float4,
    pub icon_color: vector_float4,
    pub is_icon: c_int,
    pub drop_shadow_offsets: vector_float2,
    pub drop_shadow_color: vector_float4,
    pub drop_shadow_sigma: f32,
    pub drop_shadow_padding_factor: f32,
    pub dash_length: f32,
    pub gap_lengths: vector_float2,
}

#[repr(C, align(16))]
#[derive(Debug, Copy, Clone)]
pub struct PerGlyphUniforms {
    pub origin: vector_float2,
    pub size: vector_float2,
    pub uv_left: f32,
    pub uv_top: f32,
    pub uv_width: f32,
    pub uv_height: f32,
    pub fade_start: f32,
    pub fade_end: f32,
    pub _padding: u64,
    pub color: vector_float4,
    pub is_emoji: c_int,
}

#[cfg(test)]
#[path = "shader_types_tests.rs"]
mod tests;
