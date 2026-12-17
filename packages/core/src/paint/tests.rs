// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Tests for the paint stage; they use crate internals.

mod background_clip_text;
mod box_shadow_blur_accuracy;
mod canvas2d_text_and_metrics;
mod canvas2d_wpt_pixels;
mod canvas_draw_sources;
mod clip_path_shapes;
mod counter_damage_gate;
mod css_filters;
mod damaged_subtree_skip;
mod glyph_cache_panic;
mod gradient_interpolation;
mod ink_rect;
mod inline_block_border;
mod inline_span_background;
mod negative_z_index_body_bg;
mod page_box_pending_style;
mod paint_damage;
mod paint_damage_layout_cache;
mod pdf_glyph_text;
mod rbi_image_cache;
mod render_scene_resolve_loop;
mod repeated_svg_background_budget;
mod scene_determinism;
mod svg_geometry_properties;
mod svg_mutation_resnapshot;
mod svg_pattern_fallbacks;
mod svg_sprite_use;
mod svg_view_fragment;
mod svg_zero_viewbox;
