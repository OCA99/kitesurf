// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Applies serialized Canvas 2D operations to per-canvas raster surfaces.

use std::borrow::Cow;
use std::collections::HashMap;
use std::f64::consts;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use kurbo::{
    Affine, Arc as KurboArc, BezPath, Cap, Join, ParamCurveNearest, PathEl, PathSeg, Point, Rect,
    Shape, Stroke, Vec2,
};
use peniko::color::{parse_color, AlphaColor, ColorSpaceTag, PremulRgba8, Srgb};
use peniko::Blob;
use style::color::{
    AbsoluteColor as StyleAbsoluteColor, ColorFlags as StyleColorFlags,
    ColorSpace as StyleColorSpace,
};
use style::context::QuirksMode;
use style::parser::ParserContext;
use style::stylesheets::{Origin, UrlExtraData};
use style::values::computed::color::Color as ComputedColor;
use style::values::specified::color::Color as SpecifiedColor;
use style_traits::{CssWriter, ParsingMode, ToCss as StyleToCss};
use peniko::{
    BlendMode, ColorStop, ColorStops, Compose, Extend, Fill, Gradient, ImageAlphaType, ImageBrush,
    ImageQuality, ImageSampler, InterpolationAlphaSpace, Mix,
};
use peniko::{GradientKind, LinearGradientPosition, RadialGradientPosition, SweepGradientPosition};
use serde::Deserialize;
use vello_cpu::{
    ImageSource, PaintType, PixelMetadata, Pixmap, RenderContext, Resources,
    filter_effects::{EdgeMode, Filter, FilterPrimitive},
};

use crate::paint::screenshot::encode_png;

pub const MAX_CANVAS_DIM: u32 = 4096;

const FLATTEN_OP_BUDGET: u32 = 50_000;

const MAX_ARC_RADIUS: f64 = 1e7;

/// Largest drop-shadow standard deviation kept for the filter, bounded so
/// `2 * (MAX_SHADOW_OFFSET + 3 * MAX_SHADOW_SIGMA) + MAX_CANVAS_DIM` stays
/// well inside vello's `u16` filter bbox coordinates.
const MAX_SHADOW_SIGMA: f64 = 1024.0;

/// Offsets beyond twice `MAX_CANVAS_DIM` cannot cast a shadow onto any canvas,
/// and capping here prevents `u16` overflow in vello's filter bbox expansion.
const MAX_SHADOW_OFFSET: f64 = (MAX_CANVAS_DIM as f64) * 2.0;

/// Largest shadow-filter layer kept: a full canvas at four bytes per pixel is
/// 64 MiB, so a layer beyond that cannot be a real shadow.
const MAX_SHADOW_LAYER_PIXELS: f64 = (MAX_CANVAS_DIM as f64) * (MAX_CANVAS_DIM as f64);

/// Shadow layers retained per flush. Each one holds a full expanded layer
/// buffer, so a frame stacking many shadows must not multiply the memory.
const MAX_SHADOW_LAYERS_PER_FLUSH: u32 = 64;

/// Dashes a stroke hit test may expand before it falls back to a solid pen.
const MAX_STROKE_DASHES: f64 = 50_000.0;

pub struct ResolvedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Blob<u8>,
}

/// `JSON.stringify` serializes `NaN`/`Infinity` arguments as `null`. Deserializing
/// the whole batch used to fail on the first `null`, dropping every following op.
/// Keep the value as `NaN` so the per-op finite guards ignore only that operation.
fn de_f64_vec<'de, D>(deserializer: D) -> Result<Vec<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<Option<f64>>::deserialize(deserializer)?;
    Ok(raw.into_iter().map(|v| v.unwrap_or(f64::NAN)).collect())
}

fn de_stops<'de, D>(deserializer: D) -> Result<Vec<(f64, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<(Option<f64>, String)>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|(offset, color)| offset.map(|offset| (offset, color)))
        .collect())
}

#[derive(Deserialize)]
struct RawOp {
    o: String,
    #[serde(default, deserialize_with = "de_f64_vec")]
    a: Vec<f64>,
    #[serde(default)]
    s: Option<String>,
    #[serde(default)]
    g: Option<StyleSpec>,
    #[serde(default)]
    id: Option<u32>,
    #[serde(default)]
    oc: Option<bool>,
    /// Backing-store size of a canvas source that never had a context, so a
    /// `drawImage` of it can synthesize the transparent source it would have.
    #[serde(default)]
    sw: Option<u32>,
    #[serde(default)]
    sh: Option<u32>,
}

#[derive(Deserialize)]
struct StyleSpec {
    k: String,
    #[serde(default)]
    c: Option<String>,
    #[serde(default, deserialize_with = "de_f64_vec")]
    v: Vec<f64>,
    #[serde(default, deserialize_with = "de_stops")]
    stops: Vec<(f64, String)>,
    #[serde(default)]
    id: Option<u32>,
    #[serde(default)]
    rep: Option<String>,
    #[serde(default)]
    oc: Option<bool>,
}

#[derive(Clone)]
enum StyleData {
    Solid(AlphaColor<Srgb>),
    Gradient(Gradient),
    Pattern {
        pixmap: Arc<Pixmap>,
        x_extend: Extend,
        y_extend: Extend,
    },
}

#[derive(Clone)]
struct FontSpec {
    size_px: f32,
    families: String,
    weight: f32,
    italic: bool,
    small_caps: bool,
}

impl Default for FontSpec {
    fn default() -> Self {
        FontSpec {
            size_px: 10.0,
            families: "sans-serif".to_string(),
            weight: 400.0,
            italic: false,
            small_caps: false,
        }
    }
}

#[derive(Clone)]
struct CanvasState {
    fill_style: StyleData,
    stroke_style: StyleData,
    global_alpha: f32,
    blend: BlendMode,
    stroke: Stroke,
    transform: Affine,
    font: FontSpec,
    text_align: String,
    text_baseline: String,
    direction: String,
    // BCP 47 tag used to shape text; empty means no language is set.
    lang: String,
    font_kerning: String,
    smoothing: bool,
    clip_len: usize,
    shadow_color: AlphaColor<Srgb>,
    shadow_blur: f64,
    shadow_offset_x: f64,
    shadow_offset_y: f64,
}

impl Default for CanvasState {
    fn default() -> Self {
        CanvasState {
            fill_style: StyleData::Solid(AlphaColor::new([0.0, 0.0, 0.0, 1.0])),
            stroke_style: StyleData::Solid(AlphaColor::new([0.0, 0.0, 0.0, 1.0])),
            global_alpha: 1.0,
            blend: BlendMode::new(Mix::Normal, Compose::SrcOver),
            stroke: default_stroke(),
            transform: Affine::IDENTITY,
            font: FontSpec::default(),
            text_align: "start".to_string(),
            text_baseline: "alphabetic".to_string(),
            direction: "ltr".to_string(),
            lang: String::new(),
            font_kerning: "auto".to_string(),
            smoothing: true,
            clip_len: 0,
            shadow_color: AlphaColor::TRANSPARENT,
            shadow_blur: 0.0,
            shadow_offset_x: 0.0,
            shadow_offset_y: 0.0,
        }
    }
}

fn default_stroke() -> Stroke {
    let mut s = Stroke::new(1.0);
    s.join = Join::Miter;
    s.miter_limit = 10.0;
    s.start_cap = Cap::Butt;
    s.end_cap = Cap::Butt;
    s
}

struct ClipEntry {
    path: BezPath,
    rule: Fill,
}

struct CanvasSurface {
    rctx: RenderContext,
    resources: Resources,
    width: u32,
    height: u32,
    state: CanvasState,
    stack: Vec<CanvasState>,
    clips: Vec<ClipEntry>,
    path: BezPath,
    cur: Option<Point>,
    subpath_start: Option<Point>,
    parked_paths: Vec<(BezPath, Option<Point>, Option<Point>)>,
    op_count: u32,
    dirty: bool,
    reset_pending: bool,
    raster_cache: Option<Arc<Pixmap>>,
    origin_clean: bool,
    verbatim_plane: Option<Arc<Vec<u8>>>,
    materialize_count: u32,
    /// Shadow layers queued since the last flush, bounded by
    /// `MAX_SHADOW_LAYERS_PER_FLUSH`.
    shadow_layers: u32,
}

impl CanvasSurface {
    fn new(width: u32, height: u32) -> Self {
        CanvasSurface {
            rctx: RenderContext::new(width as u16, height as u16),
            resources: Resources::new(),
            width,
            height,
            state: CanvasState::default(),
            stack: Vec::new(),
            clips: Vec::new(),
            path: BezPath::new(),
            cur: None,
            subpath_start: None,
            parked_paths: Vec::new(),
            op_count: 0,
            dirty: true,
            reset_pending: false,
            raster_cache: None,
            origin_clean: true,
            verbatim_plane: None,
            materialize_count: 0,
            shadow_layers: 0,
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.raster_cache = None;
    }

    fn reset_all(&mut self, width: u32, height: u32) {
        *self = CanvasSurface::new(width, height);
    }

    fn ctm(&self) -> Affine {
        self.state.transform
    }

    /// Compose operators that must affect the whole clip region, not just the
    /// shape's coverage, are rendered into a blend layer. vello_cpu expands a
    /// destructive layer across its full bounding box, which matches the HTML
    /// Canvas "unbounded" operator set.
    fn begin_unbounded_blend(&mut self) -> bool {
        if self.state.blend.is_destructive() {
            self.push_destructive_layer();
            self.rctx
                .set_blend_mode(BlendMode::new(Mix::Normal, Compose::SrcOver));
            true
        } else {
            self.rctx.set_blend_mode(self.state.blend);
            false
        }
    }

    /// Push the layer that applies a destructive blend across the clip region.
    /// `push_blend_layer` takes its bbox from the parent clip (the whole canvas),
    /// so a destructive fill would escape an active `clip()`. Give the layer a
    /// full-canvas clip path; vello_cpu intersects it with the clip stack.
    fn push_destructive_layer(&mut self) {
        if self.clips.is_empty() {
            self.rctx.push_blend_layer(self.state.blend);
            return;
        }
        let transform = *self.rctx.transform();
        self.rctx.set_transform(Affine::IDENTITY);
        let canvas = Rect::new(0.0, 0.0, self.width as f64, self.height as f64).to_path(0.1);
        self.rctx
            .push_layer(Some(&canvas), Some(self.state.blend), None, None, None);
        self.rctx.set_transform(transform);
    }

    fn end_unbounded_blend(&mut self, layered: bool) {
        if layered {
            self.rctx.pop_layer();
        }
    }

    /// The drop-shadow filter for the current state, or `None` when the state
    /// paints no shadow. `shadowBlur` is a blur diameter, so the filter's
    /// standard deviation is half of it.
    fn shadow_filter(&self) -> Option<Filter> {
        let color = self.state.shadow_color;
        if color.components[3] <= 0.0 {
            return None;
        }
        let (dx, dy) = (self.state.shadow_offset_x, self.state.shadow_offset_y);
        if self.state.shadow_blur <= 0.0 && dx == 0.0 && dy == 0.0 {
            return None;
        }
        // vello turns a parameter above `f32::MAX` into infinity, which then
        // spins in `plan_decimated_blur` or panics in `strip_bbox`. An offset
        // this far off-canvas casts nothing visible, so draw the shape alone.
        if !(dx.abs() <= MAX_SHADOW_OFFSET && dy.abs() <= MAX_SHADOW_OFFSET) {
            return None;
        }
        let sigma = (self.state.shadow_blur * 0.5).clamp(0.0, MAX_SHADOW_SIGMA) as f32;
        if !sigma.is_finite() {
            return None;
        }
        // vello expands the filter layer to the canvas plus the offset and blur,
        // so a far-offset shadow still allocates a huge layer. Drop the shadow
        // rather than the shape when that layer cannot be a real one.
        let pad = f64::from(sigma) * 3.0;
        let layer_w = self.width as f64 + dx.abs() + pad;
        let layer_h = self.height as f64 + dy.abs() + pad;
        if layer_w * layer_h > MAX_SHADOW_LAYER_PIXELS {
            return None;
        }
        Some(Filter::from_primitive(FilterPrimitive::DropShadow {
            dx: dx as f32,
            dy: dy as f32,
            std_deviation: sigma,
            color,
            edge_mode: EdgeMode::None,
        }))
    }

    /// Push the drop-shadow filter layer under the identity transform so vello
    /// does not scale shadow offsets/blur by the CTM. `push_filter_layer`
    /// keeps the active clip on the root viewport without dropping the shape.
    fn push_shadow_layer(&mut self) -> bool {
        if self.shadow_layers >= MAX_SHADOW_LAYERS_PER_FLUSH {
            return false;
        }
        let Some(filter) = self.shadow_filter() else {
            return false;
        };
        let transform = *self.rctx.transform();
        self.rctx.set_transform(Affine::IDENTITY);
        self.rctx.push_filter_layer(filter);
        self.rctx.set_transform(transform);
        self.shadow_layers += 1;
        true
    }

    /// Clip a fill or stroke to the pattern's painted region. A pattern's
    /// non-repeating axes must leave pixels outside the tile transparent, but
    /// vello's image sampler only offers `Pad`/`Repeat`/`Reflect`; clip to the
    /// tile bounds so `Pad` cannot smear edge pixels into the clip region.
    fn pattern_pad_clip(&self, use_stroke_style: bool) -> Option<BezPath> {
        let style = if use_stroke_style {
            &self.state.stroke_style
        } else {
            &self.state.fill_style
        };
        let StyleData::Pattern {
            pixmap,
            x_extend,
            y_extend,
        } = style
        else {
            return None;
        };
        let x_repeat = !matches!(x_extend, Extend::Pad);
        let y_repeat = !matches!(y_extend, Extend::Pad);
        if x_repeat && y_repeat {
            return None;
        }
        let (pw, ph) = (pixmap.width() as f64, pixmap.height() as f64);
        let bounds = self.canvas_bounds_in_user_space();
        let (x0, x1) = if x_repeat {
            (bounds.x0, bounds.x1)
        } else {
            (0.0, pw)
        };
        let (y0, y1) = if y_repeat {
            (bounds.y0, bounds.y1)
        } else {
            (0.0, ph)
        };
        let ctm = self.ctm();
        let mut path = BezPath::new();
        path.move_to(ctm * Point::new(x0, y0));
        path.line_to(ctm * Point::new(x1, y0));
        path.line_to(ctm * Point::new(x1, y1));
        path.line_to(ctm * Point::new(x0, y1));
        path.close_path();
        Some(path)
    }

    /// The canvas rectangle mapped back through the CTM, so a repeating
    /// pattern axis only covers the visible canvas. A singular or near-singular
    /// CTM falls back to finite large bounds.
    fn canvas_bounds_in_user_space(&self) -> Rect {
        let ctm = self.ctm();
        let det = ctm.determinant();
        if det != 0.0 && det.is_finite() {
            let inv = ctm.inverse();
            let corners = [
                Point::new(0.0, 0.0),
                Point::new(self.width as f64, 0.0),
                Point::new(0.0, self.height as f64),
                Point::new(self.width as f64, self.height as f64),
            ];
            let mut min = Point::new(f64::INFINITY, f64::INFINITY);
            let mut max = Point::new(f64::NEG_INFINITY, f64::NEG_INFINITY);
            let mut all_finite = true;
            for corner in corners {
                let p = inv * corner;
                all_finite &= p.x.is_finite() && p.y.is_finite();
                min.x = min.x.min(p.x);
                min.y = min.y.min(p.y);
                max.x = max.x.max(p.x);
                max.y = max.y.max(p.y);
            }
            if all_finite {
                return Rect::new(min.x, min.y, max.x, max.y);
            }
        }
        const BIG: f64 = 1.0e6;
        Rect::new(-BIG, -BIG, BIG, BIG)
    }

    fn setup_paint(&mut self, use_stroke_style: bool, paint_space: Affine) -> bool {
        let alpha = self.state.global_alpha.clamp(0.0, 1.0);
        let style = if use_stroke_style {
            self.state.stroke_style.clone()
        } else {
            self.state.fill_style.clone()
        };
        match style {
            StyleData::Solid(c) => {
                self.rctx
                    .set_paint(PaintType::Solid(c.multiply_alpha(alpha)));
                self.rctx.set_paint_transform(paint_space);
                false
            }
            StyleData::Gradient(g) => {
                self.rctx.set_paint(PaintType::Gradient(g));
                self.rctx.set_paint_transform(paint_space);
                alpha < 1.0
            }
            StyleData::Pattern {
                pixmap,
                x_extend,
                y_extend,
            } => {
                let quality = if self.state.smoothing {
                    ImageQuality::Medium
                } else {
                    ImageQuality::Low
                };
                self.rctx.set_paint(PaintType::Image(ImageBrush {
                    image: ImageSource::Pixmap(pixmap),
                    sampler: ImageSampler {
                        x_extend,
                        y_extend,
                        quality,
                        alpha,
                    },
                }));
                self.rctx.set_paint_transform(paint_space);
                false
            }
        }
    }

    fn covers_canvas(&self, x: f64, y: f64, w: f64, h: f64) -> bool {
        if !self.clips.is_empty() {
            return false;
        }
        let c = self.ctm().as_coeffs();
        if c[1] != 0.0 || c[2] != 0.0 {
            return false;
        }
        let p0 = self.ctm() * Point::new(x, y);
        let p1 = self.ctm() * Point::new(x + w, y + h);
        let (x0, x1) = (p0.x.min(p1.x), p0.x.max(p1.x));
        let (y0, y1) = (p0.y.min(p1.y), p0.y.max(p1.y));
        x0 <= 0.0 && y0 <= 0.0 && x1 >= self.width as f64 && y1 >= self.height as f64
    }

    fn reset_scene(&mut self) {
        self.rctx.reset();
        self.op_count = 0;
        self.reset_pending = true;
        self.shadow_layers = 0;
        self.rctx.set_transform(Affine::IDENTITY);
        for clip in &self.clips {
            self.rctx.set_fill_rule(clip.rule);
            self.rctx.push_clip_path(&clip.path);
        }
    }

    fn render_pixmap(&mut self) -> Pixmap {
        let mut pixmap = Pixmap::new(self.width as u16, self.height as u16);
        self.rctx.flush();
        // The flush releases every queued filter layer, so the per-flush budget
        // starts over for the next frame.
        self.shadow_layers = 0;
        self.rctx.render(&mut pixmap, &mut self.resources);
        pixmap
    }

    fn ensure_raster(&mut self) -> Arc<Pixmap> {
        self.materialize_verbatim();
        if let Some(p) = &self.raster_cache {
            return p.clone();
        }
        let p = Arc::new(self.render_pixmap());
        self.raster_cache = Some(p.clone());
        p
    }

    fn render_rgba(&mut self) -> Vec<u8> {
        let pixmap = self.ensure_raster();
        let mut out = vec![0u8; pixmap.data().len() * 4];
        unpremultiply_into(&mut out, pixmap.data());
        out
    }

    fn maybe_flatten(&mut self) {
        if self.op_count < FLATTEN_OP_BUDGET {
            return;
        }
        let pixmap = Arc::new(self.render_pixmap());
        for _ in 0..self.clips.len() {
            self.rctx.pop_clip();
        }
        self.rctx.reset();
        self.op_count = 1;
        self.rctx.set_transform(Affine::IDENTITY);
        self.rctx.set_fill_rule(Fill::NonZero);
        self.rctx
            .set_blend_mode(BlendMode::new(Mix::Normal, Compose::Copy));
        self.rctx.set_paint(PaintType::Image(ImageBrush {
            image: ImageSource::Pixmap(pixmap),
            sampler: ImageSampler {
                x_extend: Extend::Pad,
                y_extend: Extend::Pad,
                quality: ImageQuality::Low,
                alpha: 1.0,
            },
        }));
        self.rctx.set_paint_transform(Affine::IDENTITY);
        self.rctx
            .fill_rect(&Rect::new(0.0, 0.0, self.width as f64, self.height as f64));
        for clip in &self.clips {
            self.rctx.set_fill_rule(clip.rule);
            self.rctx.push_clip_path(&clip.path);
        }
    }

    fn fill_shape(&mut self, path: &BezPath, rule: Fill) {
        self.rctx.set_fill_rule(rule);
        self.rctx.set_transform(Affine::IDENTITY);
        let layered = self.begin_unbounded_blend();
        let shadowed = self.push_shadow_layer();
        let pad_clip = self.pattern_pad_clip(false);
        if let Some(clip) = &pad_clip {
            self.rctx.set_fill_rule(Fill::NonZero);
            self.rctx.push_clip_path(clip);
            self.rctx.set_fill_rule(rule);
        }
        let ctm = self.ctm();
        let needs_layer = self.setup_paint(false, ctm);
        if needs_layer {
            self.rctx
                .push_opacity_layer(self.state.global_alpha.clamp(0.0, 1.0));
        }
        self.rctx.fill_path(path);
        if needs_layer {
            self.rctx.pop_layer();
        }
        if pad_clip.is_some() {
            self.rctx.pop_clip();
        }
        if shadowed {
            self.rctx.pop_layer();
        }
        self.end_unbounded_blend(layered);
        self.op_count += 1;
        self.mark_dirty();
        self.maybe_flatten();
    }

    fn stroke_shape(&mut self, device_path: &BezPath) {
        let ctm = self.ctm();
        let det = ctm.determinant();
        if det == 0.0 || !det.is_finite() {
            return;
        }
        let mut user_path = device_path.clone();
        user_path.apply_affine(ctm.inverse());
        self.rctx.set_transform(ctm);
        self.rctx.set_stroke(self.state.stroke.clone());
        let pad_clip = self.pattern_pad_clip(true);
        let layered = self.begin_unbounded_blend();
        let shadowed = self.push_shadow_layer();
        if let Some(clip) = &pad_clip {
            let transform = *self.rctx.transform();
            self.rctx.set_transform(Affine::IDENTITY);
            self.rctx.set_fill_rule(Fill::NonZero);
            self.rctx.push_clip_path(clip);
            self.rctx.set_transform(transform);
        }
        let needs_layer = self.setup_paint(true, Affine::IDENTITY);
        if needs_layer {
            self.rctx
                .push_opacity_layer(self.state.global_alpha.clamp(0.0, 1.0));
        }
        self.rctx.stroke_path(&user_path);
        if needs_layer {
            self.rctx.pop_layer();
        }
        if pad_clip.is_some() {
            self.rctx.pop_clip();
        }
        if shadowed {
            self.rctx.pop_layer();
        }
        self.end_unbounded_blend(layered);
        self.op_count += 1;
        self.mark_dirty();
        self.maybe_flatten();
    }

    fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if self.covers_canvas(x, y, w, h) {
            self.reset_scene();
            self.mark_dirty();
            return;
        }
        self.rctx.set_transform(self.ctm());
        self.rctx.set_fill_rule(Fill::NonZero);
        self.rctx
            .set_blend_mode(BlendMode::new(Mix::Normal, Compose::Clear));
        self.rctx
            .set_paint(PaintType::Solid(AlphaColor::new([0.0, 0.0, 0.0, 1.0])));
        self.rctx.set_paint_transform(Affine::IDENTITY);
        self.rctx.fill_rect(&Rect::new(x, y, x + w, y + h));
        self.op_count += 1;
        self.mark_dirty();
        self.maybe_flatten();
    }

    fn put_image_data(&mut self, dx: f64, dy: f64, w: u32, h: u32, mut rgba: Vec<u8>) {
        let plane_len = (w as usize) * (h as usize) * 4;
        if dx == 0.0 && dy == 0.0 && w == self.width && h == self.height && rgba.len() >= plane_len
        {
            rgba.truncate(plane_len);
            self.verbatim_plane = Some(Arc::new(rgba));
            self.op_count = 1;
            self.mark_dirty();
            return;
        }
        self.materialize_verbatim();
        self.put_image_data_scene(dx, dy, w, h, &rgba);
    }

    fn materialize_verbatim(&mut self) {
        if let Some(plane) = self.verbatim_plane.take() {
            self.materialize_count = self.materialize_count.wrapping_add(1);
            let (w, h) = (self.width, self.height);
            self.put_image_data_scene(0.0, 0.0, w, h, &plane);
        }
    }

    fn put_image_data_scene(&mut self, dx: f64, dy: f64, w: u32, h: u32, rgba: &[u8]) {
        let Some(pixmap) = pixmap_from_straight_rgba(w, h, rgba) else {
            return;
        };
        let covers_bitmap = dx <= 0.0
            && dy <= 0.0
            && dx + (w as f64) >= self.width as f64
            && dy + (h as f64) >= self.height as f64;
        if covers_bitmap {
            self.reset_scene();
        }
        for _ in 0..self.clips.len() {
            self.rctx.pop_clip();
        }
        self.rctx.set_transform(Affine::IDENTITY);
        self.rctx.set_fill_rule(Fill::NonZero);
        self.rctx
            .set_blend_mode(BlendMode::new(Mix::Normal, Compose::Copy));
        self.rctx.set_paint(PaintType::Image(ImageBrush {
            image: ImageSource::Pixmap(Arc::new(pixmap)),
            sampler: ImageSampler {
                x_extend: Extend::Pad,
                y_extend: Extend::Pad,
                quality: ImageQuality::Low,
                alpha: 1.0,
            },
        }));
        self.rctx.set_paint_transform(Affine::translate((dx, dy)));
        self.rctx
            .fill_rect(&Rect::new(dx, dy, dx + w as f64, dy + h as f64));
        for clip in &self.clips {
            self.rctx.set_fill_rule(clip.rule);
            self.rctx.push_clip_path(&clip.path);
        }
        self.op_count += 1;
        self.mark_dirty();
        self.maybe_flatten();
    }

    fn draw_image(&mut self, src: Arc<Pixmap>, source_size: (f64, f64), a: &[f64]) {
        // `source_size` is the image's logical size; the pixmap backing it can
        // be smaller (a shared 1×1 transparent canvas backing), so the paint
        // transform scales the pixmap up to the logical source rectangle.
        let (iw, ih) = source_size;
        let pixmap_to_source = Affine::scale_non_uniform(
            iw / src.width().max(1) as f64,
            ih / src.height().max(1) as f64,
        );
        // The 3-, 5- and 9-argument forms serialize as 2, 4 and 8 numbers, so
        // an explicit negative source or destination rectangle keeps its sign
        // instead of colliding with an omitted-rectangle sentinel.
        let (sx, sy, sw, sh, dx, dy, dw, dh) = match a {
            [dx, dy] => (0.0, 0.0, iw, ih, *dx, *dy, iw, ih),
            [dx, dy, dw, dh] => (0.0, 0.0, iw, ih, *dx, *dy, *dw, *dh),
            [sx, sy, sw, sh, dx, dy, dw, dh, ..] => (*sx, *sy, *sw, *sh, *dx, *dy, *dw, *dh),
            _ => return,
        };
        if !(sx.is_finite()
            && sy.is_finite()
            && sw.is_finite()
            && sh.is_finite()
            && dx.is_finite()
            && dy.is_finite()
            && dw.is_finite()
            && dh.is_finite())
        {
            return;
        }
        if sw == 0.0 || sh == 0.0 || dw == 0.0 || dh == 0.0 {
            return;
        }
        // The source rectangle is clipped to the image and the destination
        // rectangle is cropped proportionally (HTML Canvas 2D drawImage).
        let sx0 = sx.min(sx + sw);
        let sy0 = sy.min(sy + sh);
        let sx1 = sx.max(sx + sw);
        let sy1 = sy.max(sy + sh);
        let cx0 = sx0.max(0.0);
        let cy0 = sy0.max(0.0);
        let cx1 = sx1.min(iw);
        let cy1 = sy1.min(ih);
        if cx1 <= cx0 || cy1 <= cy0 {
            return;
        }
        let scale_x = dw / sw;
        let scale_y = dh / sh;
        if !scale_x.is_finite() || !scale_y.is_finite() {
            return;
        }
        // Destination-space corners of the clipped source region. The scale
        // keeps its sign so negative source/destination extents mirror the image.
        let d0x = dx + (cx0 - sx) * scale_x;
        let d0y = dy + (cy0 - sy) * scale_y;
        let d1x = dx + (cx1 - sx) * scale_x;
        let d1y = dy + (cy1 - sy) * scale_y;
        let rect = Rect::new(d0x.min(d1x), d0y.min(d1y), d0x.max(d1x), d0y.max(d1y));
        let quality = if self.state.smoothing {
            ImageQuality::Medium
        } else {
            ImageQuality::Low
        };
        self.rctx.set_transform(self.ctm());
        self.rctx.set_fill_rule(Fill::NonZero);
        let layered = self.begin_unbounded_blend();
        let shadowed = self.push_shadow_layer();
        self.rctx.set_paint(PaintType::Image(ImageBrush {
            image: ImageSource::Pixmap(src),
            sampler: ImageSampler {
                x_extend: Extend::Pad,
                y_extend: Extend::Pad,
                quality,
                alpha: self.state.global_alpha.clamp(0.0, 1.0),
            },
        }));
        let paint_tf = Affine::translate((dx, dy))
            * Affine::scale_non_uniform(scale_x, scale_y)
            * Affine::translate((-sx, -sy))
            * pixmap_to_source;
        self.rctx.set_paint_transform(paint_tf);
        self.rctx.fill_rect(&rect);
        if shadowed {
            self.rctx.pop_layer();
        }
        self.end_unbounded_blend(layered);
        self.op_count += 1;
        self.mark_dirty();
        self.maybe_flatten();
    }

    fn text(&mut self, text: &str, x: f64, y: f64, max_width: Option<f64>, stroke: bool) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let layout = match shape_text(
            &self.state.font,
            text,
            &self.state.lang,
            self.state.font_kerning != "none",
        ) {
            Some(l) => l,
            None => return,
        };
        let width = layout.full_width() as f64;
        if width <= 0.0 && text.is_empty() {
            return;
        }
        let sx = match max_width {
            Some(mw) if mw <= 0.0 => return,
            Some(mw) if width > mw && width > 0.0 => mw / width,
            _ => 1.0,
        };
        let (ascent, descent, x_height) = layout_font_metrics(&layout, self.state.font.size_px);
        let layout_baseline = layout
            .lines()
            .next()
            .map(|l| l.metrics().baseline)
            .unwrap_or(ascent) as f64;
        let rtl = self.state.direction == "rtl";
        let offset = -(width * sx);
        let align_dx = match self.state.text_align.as_str() {
            "center" => offset / 2.0,
            "right" => offset,
            "end" if !rtl => offset,
            "start" if rtl => offset,
            _ => 0.0,
        };
        // The hanging baseline sits at the font's x-height and the ideographic
        // baseline half an em descent above the alphabetic baseline. Both are
        // derived from the em box and keep their own offset instead of
        // collapsing onto `top`/`bottom`.
        let (_, em_descent) = em_height_split(ascent, descent, self.state.font.size_px);
        let hanging_dy = x_height.unwrap_or(ascent * 0.5) as f64;
        let ideographic_dy = (em_descent * 0.5) as f64;
        let baseline_dy = match self.state.text_baseline.as_str() {
            "top" => ascent as f64,
            "hanging" => hanging_dy,
            "middle" => (ascent - descent) as f64 / 2.0,
            "bottom" => -(descent as f64),
            "ideographic" => ideographic_dy,
            _ => 0.0,
        };
        let local = Affine::translate((x + align_dx, y + baseline_dy - layout_baseline))
            * Affine::scale_non_uniform(sx, 1.0);
        let tf = self.ctm() * local;
        self.rctx.set_transform(tf);
        let layered = self.begin_unbounded_blend();
        let shadowed = self.push_shadow_layer();
        let det = local.determinant();
        let paint_tf = if det != 0.0 && det.is_finite() {
            local.inverse()
        } else {
            Affine::IDENTITY
        };
        let needs_layer = self.setup_paint(stroke, paint_tf);
        if needs_layer {
            self.rctx
                .push_opacity_layer(self.state.global_alpha.clamp(0.0, 1.0));
        }
        if stroke {
            self.rctx.set_stroke(self.state.stroke.clone());
        } else {
            self.rctx.set_fill_rule(Fill::NonZero);
        }
        for line in layout.lines() {
            for item in line.items() {
                let parley::layout::PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };
                let run = glyph_run.run();
                let font = run.font();
                let font_size = run.font_size();
                let synthesis = run.synthesis();
                let glyph_tf = synthesis
                    .skew()
                    .map(|angle| Affine::skew(angle.to_radians().tan() as f64, 0.0))
                    .unwrap_or(Affine::IDENTITY);
                let glyphs = glyph_run.positioned_glyphs().map(|g| vello_cpu::Glyph {
                    id: g.id,
                    x: g.x,
                    y: g.y,
                });
                let builder = self
                    .rctx
                    .glyph_run(&mut self.resources, font)
                    .font_size(font_size)
                    .hint(false)
                    .normalized_coords(bytemuck::cast_slice(run.normalized_coords()))
                    .glyph_transform(glyph_tf);
                // A glyph that fails to render is skipped; the rest of the
                // run still draws, as in anyrender_vello_cpu.
                let _ = if stroke {
                    builder.stroke_glyphs(glyphs)
                } else {
                    builder.fill_glyphs(glyphs)
                };
            }
        }
        if needs_layer {
            self.rctx.pop_layer();
        }
        if shadowed {
            self.rctx.pop_layer();
        }
        self.end_unbounded_blend(layered);
        self.op_count += 1;
        self.mark_dirty();
        self.maybe_flatten();
    }

    fn move_to(&mut self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let p = self.ctm() * Point::new(x, y);
        self.path.move_to(p);
        self.cur = Some(p);
        self.subpath_start = Some(p);
    }

    fn line_to(&mut self, x: f64, y: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let p = self.ctm() * Point::new(x, y);
        if self.cur.is_none() {
            self.path.move_to(p);
            self.subpath_start = Some(p);
        } else {
            self.path.line_to(p);
        }
        self.cur = Some(p);
    }

    fn quad_to(&mut self, cx: f64, cy: f64, x: f64, y: f64) {
        if ![cx, cy, x, y].iter().all(|v| v.is_finite()) {
            return;
        }
        let c = self.ctm() * Point::new(cx, cy);
        let p = self.ctm() * Point::new(x, y);
        if self.cur.is_none() {
            self.path.move_to(c);
            self.subpath_start = Some(c);
        }
        self.path.quad_to(c, p);
        self.cur = Some(p);
    }

    fn bezier_to(&mut self, c1x: f64, c1y: f64, c2x: f64, c2y: f64, x: f64, y: f64) {
        if ![c1x, c1y, c2x, c2y, x, y].iter().all(|v| v.is_finite()) {
            return;
        }
        let c1 = self.ctm() * Point::new(c1x, c1y);
        let c2 = self.ctm() * Point::new(c2x, c2y);
        let p = self.ctm() * Point::new(x, y);
        if self.cur.is_none() {
            self.path.move_to(c1);
            self.subpath_start = Some(c1);
        }
        self.path.curve_to(c1, c2, p);
        self.cur = Some(p);
    }

    fn svg_path(&mut self, data: &str) {
        let Ok(mut parsed) = BezPath::from_svg(data) else {
            return;
        };
        parsed.apply_affine(self.ctm());
        for el in parsed.elements() {
            match *el {
                PathEl::MoveTo(p) => {
                    self.path.move_to(p);
                    self.cur = Some(p);
                    self.subpath_start = Some(p);
                }
                PathEl::LineTo(p) => {
                    self.path.line_to(p);
                    self.cur = Some(p);
                }
                PathEl::QuadTo(c, p) => {
                    self.path.quad_to(c, p);
                    self.cur = Some(p);
                }
                PathEl::CurveTo(c1, c2, p) => {
                    self.path.curve_to(c1, c2, p);
                    self.cur = Some(p);
                }
                PathEl::ClosePath => {
                    self.path.close_path();
                    self.cur = self.subpath_start;
                }
            }
        }
    }

    fn close_path(&mut self) {
        if self.cur.is_some() {
            self.path.close_path();
            self.cur = self.subpath_start;
        }
    }

    fn rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if ![x, y, w, h].iter().all(|v| v.is_finite()) {
            return;
        }
        self.move_to(x, y);
        self.line_to(x + w, y);
        self.line_to(x + w, y + h);
        self.line_to(x, y + h);
        self.close_path();
        self.move_to(x, y);
    }

    fn round_rect(&mut self, x: f64, y: f64, w: f64, h: f64, r: &[f64]) {
        if r.len() < 8
            || ![x, y, w, h].iter().all(|v| v.is_finite())
            || !r[..8].iter().all(|v| v.is_finite())
        {
            return;
        }
        // The radii are ordered top-left, top-right, bottom-right, bottom-left.
        // A negative width or height flips the rectangle, so each radius stays
        // with the edge it rounds, and the outline is walked in reverse. Two
        // flips cancel, leaving the clockwise outline of an unflipped rect.
        let mut r: Vec<f64> = r[..8].iter().map(|v| v.max(0.0)).collect();
        let flipped_x = w < 0.0;
        let flipped_y = h < 0.0;
        if flipped_x {
            r.swap(0, 2);
            r.swap(1, 3);
            r.swap(4, 6);
            r.swap(5, 7);
        }
        if flipped_y {
            r.swap(0, 6);
            r.swap(1, 7);
            r.swap(2, 4);
            r.swap(3, 5);
        }
        let reversed = flipped_x != flipped_y;
        let (x, w) = if flipped_x { (x + w, -w) } else { (x, w) };
        let (y, h) = if flipped_y { (y + h, -h) } else { (y, h) };
        let mut scale: f64 = 1.0;
        for (a, b, side) in [
            (r[0], r[2], w),
            (r[4], r[6], w),
            (r[1], r[7], h),
            (r[3], r[5], h),
        ] {
            if a + b > side && a + b > 0.0 {
                scale = scale.min(side / (a + b));
            }
        }
        for v in r.iter_mut() {
            *v *= scale;
        }
        // The scaled corners can still be huge, and kurbo flattens an arc in
        // proportion to its radius. Skip the op before it allocates.
        let has_radius = r.iter().any(|v| *v > 0.0);
        if r.iter().any(|v| *v > MAX_ARC_RADIUS)
            || !(x + w).is_finite()
            || !(y + h).is_finite()
            || (has_radius && (w.abs() > MAX_ARC_RADIUS || h.abs() > MAX_ARC_RADIUS))
        {
            return;
        }
        let mut p = BezPath::new();
        let corner = |p: &mut BezPath, cx: f64, cy: f64, rx: f64, ry: f64, a0: f64, sweep: f64| {
            if rx <= 0.0 || ry <= 0.0 {
                return;
            }
            let arc = KurboArc {
                center: Point::new(cx, cy),
                radii: Vec2::new(rx, ry),
                start_angle: a0,
                sweep_angle: sweep,
                x_rotation: 0.0,
            };
            for el in arc.append_iter(0.1) {
                p.push(el);
            }
        };
        let quarter = consts::FRAC_PI_2;
        if reversed {
            p.move_to((x + r[0], y));
            corner(&mut p, x + r[0], y + r[1], r[0], r[1], -quarter, -quarter);
            p.line_to((x, y + h - r[7]));
            corner(
                &mut p,
                x + r[6],
                y + h - r[7],
                r[6],
                r[7],
                consts::PI,
                -quarter,
            );
            p.line_to((x + w - r[4], y + h));
            corner(
                &mut p,
                x + w - r[4],
                y + h - r[5],
                r[4],
                r[5],
                quarter,
                -quarter,
            );
            p.line_to((x + w, y + r[3]));
            corner(&mut p, x + w - r[2], y + r[3], r[2], r[3], 0.0, -quarter);
            p.line_to((x + r[0], y));
        } else {
            p.move_to((x + r[0], y));
            p.line_to((x + w - r[2], y));
            corner(
                &mut p,
                x + w - r[2],
                y + r[3],
                r[2],
                r[3],
                -quarter,
                quarter,
            );
            p.line_to((x + w, y + h - r[5]));
            corner(&mut p, x + w - r[4], y + h - r[5], r[4], r[5], 0.0, quarter);
            p.line_to((x + r[6], y + h));
            corner(&mut p, x + r[6], y + h - r[7], r[6], r[7], quarter, quarter);
            p.line_to((x, y + r[1]));
            corner(&mut p, x + r[0], y + r[1], r[0], r[1], consts::PI, quarter);
        }
        p.close_path();
        p.apply_affine(self.ctm());
        for el in p.elements() {
            self.path.push(*el);
        }
        self.move_to(x, y);
    }

    fn ellipse_arc(
        &mut self,
        center: Point,
        radii: Vec2,
        rotation: f64,
        a0: f64,
        a1: f64,
        ccw: bool,
    ) {
        if !center.x.is_finite()
            || !center.y.is_finite()
            || !radii.x.is_finite()
            || !radii.y.is_finite()
            || !rotation.is_finite()
            || !a0.is_finite()
            || !a1.is_finite()
        {
            return;
        }
        if radii.x < 0.0 || radii.y < 0.0 {
            return;
        }
        // kurbo flattens an arc in proportion to its radius, so a huge finite
        // radius allocates gigabytes. Reject anything whose extent overflows.
        let (rx, ry) = (radii.x, radii.y);
        if rx > MAX_ARC_RADIUS
            || ry > MAX_ARC_RADIUS
            || !(rx * 2.0).is_finite()
            || !(ry * 2.0).is_finite()
            || !(center.x + rx).is_finite()
            || !(center.y + ry).is_finite()
        {
            return;
        }
        let mut sweep = a1 - a0;
        // A full turn is drawn only when the sweep reaches a whole turn in the
        // arc's own direction (clockwise `>= 2*PI`, anticlockwise `<= -2*PI`,
        // plus the exact `+2*PI` `arc(0, 2*PI, true)` produces); a sweep past a
        // whole turn the other way wraps modulo `2*PI` or it would reverse the arc.
        const FULL_TURN_EPSILON: f64 = 1e-9;
        let full_turn = if ccw {
            sweep <= -consts::TAU || (sweep - consts::TAU).abs() <= FULL_TURN_EPSILON
        } else {
            sweep >= consts::TAU
        };
        if full_turn {
            sweep = if ccw { -consts::TAU } else { consts::TAU };
        } else if ccw {
            sweep = sweep.rem_euclid(consts::TAU);
            if sweep > 0.0 {
                sweep -= consts::TAU;
            }
        } else {
            sweep = sweep.rem_euclid(consts::TAU);
        }
        let arc = KurboArc {
            center,
            radii,
            start_angle: a0,
            sweep_angle: sweep,
            x_rotation: rotation,
        };
        let mut seg = BezPath::new();
        let start = Point::new(
            center.x + radii.x * a0.cos() * rotation.cos() - radii.y * a0.sin() * rotation.sin(),
            center.y + radii.x * a0.cos() * rotation.sin() + radii.y * a0.sin() * rotation.cos(),
        );
        seg.move_to(start);
        for el in arc.append_iter(0.1) {
            seg.push(el);
        }
        seg.apply_affine(self.ctm());
        let dev_start = self.ctm() * start;
        if self.cur.is_some() {
            self.path.line_to(dev_start);
        } else {
            self.path.move_to(dev_start);
            self.subpath_start = Some(dev_start);
        }
        let mut last = dev_start;
        for el in seg.elements().iter().skip(1) {
            self.path.push(*el);
            last = match el {
                PathEl::MoveTo(p) | PathEl::LineTo(p) => *p,
                PathEl::QuadTo(_, p) => *p,
                PathEl::CurveTo(_, _, p) => *p,
                PathEl::ClosePath => last,
            };
        }
        self.cur = Some(last);
    }

    fn arc_to(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, r: f64) {
        if ![x1, y1, x2, y2, r].iter().all(|v| v.is_finite()) {
            return;
        }
        if r < 0.0 {
            return;
        }
        if r > MAX_ARC_RADIUS || !(r * 2.0).is_finite() {
            return;
        }
        let inv = self.ctm().inverse();
        let p0 = match self.cur {
            Some(dev) => inv * dev,
            None => {
                self.move_to(x1, y1);
                return;
            }
        };
        let p1 = Point::new(x1, y1);
        let p2 = Point::new(x2, y2);
        let v0 = (p0 - p1).normalize();
        let v1 = (p2 - p1).normalize();
        let cross = v0.x * v1.y - v0.y * v1.x;
        if !v0.x.is_finite() || !v1.x.is_finite() || cross.abs() < 1e-9 || r == 0.0 {
            self.line_to(x1, y1);
            return;
        }
        let half = (v0.dot(v1)).clamp(-1.0, 1.0).acos() / 2.0;
        let dist = r / half.tan();
        let t0 = p1 + v0 * dist;
        let t1 = p1 + v1 * dist;
        let bisector = (v0 + v1).normalize();
        let center = p1 + bisector * (r / half.sin());
        if !(center.x + r).is_finite() || !(center.y + r).is_finite() {
            return;
        }
        let a0 = (t0.y - center.y).atan2(t0.x - center.x);
        let a1 = (t1.y - center.y).atan2(t1.x - center.x);
        self.line_to(t0.x, t0.y);
        // arcTo always traces the corner-side arc, whose sweep is at most a
        // half turn. `atan2` returns angles in (-PI, PI], so normalising the
        // difference to that range picks that arc regardless of the turn
        // direction; the transformed circle may also be an ellipse.
        let mut sweep = a1 - a0;
        if sweep > consts::PI {
            sweep -= consts::TAU;
        } else if sweep <= -consts::PI {
            sweep += consts::TAU;
        }
        let arc = KurboArc {
            center,
            radii: Vec2::new(r, r),
            start_angle: a0,
            sweep_angle: sweep,
            x_rotation: 0.0,
        };
        let mut seg = BezPath::new();
        seg.move_to(t0);
        for el in arc.append_iter(0.1) {
            seg.push(el);
        }
        seg.apply_affine(self.ctm());
        let mut last = self.ctm() * t0;
        for el in seg.elements().iter().skip(1) {
            self.path.push(*el);
            last = match el {
                PathEl::MoveTo(p) | PathEl::LineTo(p) => *p,
                PathEl::QuadTo(_, p) => *p,
                PathEl::CurveTo(_, _, p) => *p,
                PathEl::ClosePath => last,
            };
        }
        self.cur = Some(last);
    }

    fn clip(&mut self, rule: Fill) {
        let path = self.path.clone();
        self.rctx.set_fill_rule(rule);
        self.rctx.set_transform(Affine::IDENTITY);
        self.rctx.push_clip_path(&path);
        self.clips.push(ClipEntry { path, rule });
    }

    fn save(&mut self) {
        let mut snap = self.state.clone();
        snap.clip_len = self.clips.len();
        self.stack.push(snap);
    }

    fn restore(&mut self) {
        let Some(snap) = self.stack.pop() else { return };
        while self.clips.len() > snap.clip_len {
            self.clips.pop();
            self.rctx.pop_clip();
        }
        self.state = snap;
    }
}

struct ImageCacheEntry {
    rgba_id: u64,
    pixmap: Arc<Pixmap>,
    bytes: usize,
    last_used: u64,
}

// The DOM already owns the decoded pixels. Keep up to 32 additional 256 x 256
// RGBA pixmaps for repeated draws, or the current image if it alone is larger.
const MAX_IMAGE_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub struct CanvasRegistry {
    surfaces: HashMap<u32, CanvasSurface>,
    image_cache: HashMap<u32, ImageCacheEntry>,
    image_cache_bytes: usize,
    image_cache_clock: u64,
    /// Shared 1×1 transparent backing for context-less canvases. A canvas with
    /// no 2D context is fully transparent, so every such source scales this
    /// instead of allocating a full-size pixmap per `drawImage`.
    transparent: Option<Arc<Pixmap>>,
}

impl CanvasRegistry {
    fn transparent_pixmap(&mut self) -> Arc<Pixmap> {
        self.transparent
            .get_or_insert_with(transparent_pixmap)
            .clone()
    }

    pub fn apply_ops(
        &mut self,
        node_id: u32,
        ops_json: &str,
        resolve_image: &mut dyn FnMut(u32) -> Option<ResolvedImage>,
    ) -> i32 {
        let ops: Vec<RawOp> = match serde_json::from_str(ops_json) {
            Ok(v) => v,
            Err(_) => return -1,
        };
        let mut surf = self
            .surfaces
            .remove(&node_id)
            .unwrap_or_else(|| CanvasSurface::new(300, 150));
        let mut applied = 0;
        for op in &ops {
            if self.apply_one(node_id, &mut surf, op, resolve_image) {
                applied += 1;
            }
        }
        self.surfaces.insert(node_id, surf);
        applied
    }

    fn apply_one(
        &mut self,
        current_id: u32,
        surf: &mut CanvasSurface,
        op: &RawOp,
        resolve_image: &mut dyn FnMut(u32) -> Option<ResolvedImage>,
    ) -> bool {
        let a = &op.a;
        let n = |i: usize| a.get(i).copied().unwrap_or(0.0);
        surf.materialize_verbatim();
        match op.o.as_str() {
            "resize" => {
                let w = (n(0) as u32).clamp(1, MAX_CANVAS_DIM);
                let h = (n(1) as u32).clamp(1, MAX_CANVAS_DIM);
                surf.reset_all(w, h);
            }
            "save" => surf.save(),
            "restore" => surf.restore(),
            "setTransform" => {
                if a.len() >= 6 && a.iter().all(|v| v.is_finite()) {
                    surf.state.transform = Affine::new([n(0), n(1), n(2), n(3), n(4), n(5)]);
                }
            }
            "transform" => {
                if a.len() >= 6 && a.iter().all(|v| v.is_finite()) {
                    surf.state.transform *= Affine::new([n(0), n(1), n(2), n(3), n(4), n(5)]);
                }
            }
            "resetTransform" => surf.state.transform = Affine::IDENTITY,
            "translate" => {
                if a.iter().all(|v| v.is_finite()) {
                    surf.state.transform *= Affine::translate((n(0), n(1)));
                }
            }
            "scale" => {
                if a.iter().all(|v| v.is_finite()) {
                    surf.state.transform *= Affine::scale_non_uniform(n(0), n(1));
                }
            }
            "rotate" => {
                if n(0).is_finite() {
                    surf.state.transform *= Affine::rotate(n(0));
                }
            }
            "fillStyle" | "strokeStyle" => {
                let Some(spec) = &op.g else { return false };
                let Some(style) = self.build_style(current_id, surf, spec, resolve_image) else {
                    return false;
                };
                if op.o == "fillStyle" {
                    surf.state.fill_style = style;
                } else {
                    surf.state.stroke_style = style;
                }
            }
            "alpha" => {
                let v = n(0);
                if v.is_finite() && (0.0..=1.0).contains(&v) {
                    surf.state.global_alpha = v as f32;
                }
            }
            "composite" => {
                if let Some(b) = op.s.as_deref().and_then(parse_composite) {
                    surf.state.blend = b;
                }
            }
            "lineWidth" => {
                let v = n(0);
                if v.is_finite() && v > 0.0 {
                    surf.state.stroke.width = v;
                }
            }
            "miterLimit" => {
                let v = n(0);
                if v.is_finite() && v > 0.0 {
                    surf.state.stroke.miter_limit = v;
                }
            }
            "lineCap" => {
                surf.state.stroke.start_cap = match op.s.as_deref() {
                    Some("round") => Cap::Round,
                    Some("square") => Cap::Square,
                    _ => Cap::Butt,
                };
                surf.state.stroke.end_cap = surf.state.stroke.start_cap;
            }
            "lineJoin" => {
                surf.state.stroke.join = match op.s.as_deref() {
                    Some("round") => Join::Round,
                    Some("bevel") => Join::Bevel,
                    _ => Join::Miter,
                };
            }
            "lineDash" => {
                if a.iter().all(|v| v.is_finite() && *v >= 0.0) {
                    surf.state.stroke.dash_pattern = a.iter().copied().collect();
                }
            }
            "lineDashOffset" => {
                if n(0).is_finite() {
                    surf.state.stroke.dash_offset = n(0);
                }
            }
            "font" => {
                if let Some(spec) = op.s.as_deref().and_then(parse_font_shorthand) {
                    surf.state.font = spec;
                }
            }
            "textAlign" => surf.state.text_align = op.s.clone().unwrap_or_default(),
            "textBaseline" => surf.state.text_baseline = op.s.clone().unwrap_or_default(),
            "direction" => surf.state.direction = op.s.clone().unwrap_or_default(),
            "lang" => surf.state.lang = op.s.clone().unwrap_or_default(),
            "fontKerning" => surf.state.font_kerning = op.s.clone().unwrap_or_default(),
            "smoothing" => surf.state.smoothing = n(0) != 0.0,
            "shadowColor" => {
                let css =
                    op.g.as_ref()
                        .filter(|spec| spec.k == "color")
                        .and_then(|spec| spec.c.as_deref());
                if let Some(color) = css.and_then(parse_canvas_color) {
                    surf.state.shadow_color = color;
                }
            }
            "shadowBlur" => {
                let v = n(0);
                if v.is_finite() && v >= 0.0 {
                    surf.state.shadow_blur = v;
                }
            }
            "shadowOffsetX" => {
                if n(0).is_finite() {
                    surf.state.shadow_offset_x = n(0);
                }
            }
            "shadowOffsetY" => {
                if n(0).is_finite() {
                    surf.state.shadow_offset_y = n(0);
                }
            }
            "fillRect" => {
                let (x, y, w, h) = (n(0), n(1), n(2), n(3));
                if ![x, y, w, h].iter().all(|v| v.is_finite()) || w == 0.0 || h == 0.0 {
                    return true;
                }
                let opaque_solid = matches!(
                    (&surf.state.fill_style, surf.state.global_alpha),
                    (StyleData::Solid(c), 1.0) if c.components[3] >= 1.0
                );
                if opaque_solid
                    && surf.state.blend == BlendMode::new(Mix::Normal, Compose::SrcOver)
                    && surf.covers_canvas(x, y, w, h)
                {
                    surf.reset_scene();
                }
                let mut p = BezPath::new();
                p.move_to((x, y));
                p.line_to((x + w, y));
                p.line_to((x + w, y + h));
                p.line_to((x, y + h));
                p.close_path();
                p.apply_affine(surf.ctm());
                surf.fill_shape(&p, Fill::NonZero);
            }
            "strokeRect" => {
                let (x, y, w, h) = (n(0), n(1), n(2), n(3));
                if ![x, y, w, h].iter().all(|v| v.is_finite()) {
                    return true;
                }
                let mut p = BezPath::new();
                p.move_to((x, y));
                p.line_to((x + w, y));
                p.line_to((x + w, y + h));
                p.line_to((x, y + h));
                p.close_path();
                p.apply_affine(surf.ctm());
                surf.stroke_shape(&p);
            }
            "clearRect" => {
                let (x, y, w, h) = (n(0), n(1), n(2), n(3));
                if [x, y, w, h].iter().all(|v| v.is_finite()) {
                    surf.clear_rect(x, y, w, h);
                }
            }
            "beginPath" => {
                surf.path = BezPath::new();
                surf.cur = None;
                surf.subpath_start = None;
            }
            "closePath" => surf.close_path(),
            "pathPush" => {
                let parked = (
                    std::mem::take(&mut surf.path),
                    surf.cur.take(),
                    surf.subpath_start.take(),
                );
                surf.parked_paths.push(parked);
            }
            "pathPop" => {
                if let Some((path, cur, start)) = surf.parked_paths.pop() {
                    surf.path = path;
                    surf.cur = cur;
                    surf.subpath_start = start;
                }
            }
            "svgPath" => surf.svg_path(op.s.as_deref().unwrap_or_default()),
            "moveTo" => surf.move_to(n(0), n(1)),
            "lineTo" => surf.line_to(n(0), n(1)),
            "quad" => surf.quad_to(n(0), n(1), n(2), n(3)),
            "bezier" => surf.bezier_to(n(0), n(1), n(2), n(3), n(4), n(5)),
            "arc" => surf.ellipse_arc(
                Point::new(n(0), n(1)),
                Vec2::new(n(2), n(2)),
                0.0,
                n(3),
                n(4),
                n(5) != 0.0,
            ),
            "arcTo" => surf.arc_to(n(0), n(1), n(2), n(3), n(4)),
            "ellipse" => surf.ellipse_arc(
                Point::new(n(0), n(1)),
                Vec2::new(n(2), n(3)),
                n(4),
                n(5),
                n(6),
                n(7) != 0.0,
            ),
            "rect" => surf.rect(n(0), n(1), n(2), n(3)),
            "roundRect" => {
                let radii: Vec<f64> = a.iter().skip(4).copied().collect();
                surf.round_rect(n(0), n(1), n(2), n(3), &radii);
            }
            "fill" => {
                let rule = fill_rule(op.s.as_deref());
                let p = surf.path.clone();
                surf.fill_shape(&p, rule);
            }
            "stroke" => {
                let p = surf.path.clone();
                surf.stroke_shape(&p);
            }
            "clip" => surf.clip(fill_rule(op.s.as_deref())),
            "fillText" | "strokeText" => {
                let text = op.s.clone().unwrap_or_default();
                let max_w = a.get(2).copied().filter(|v| v.is_finite());
                surf.text(&text, n(0), n(1), max_w, op.o == "strokeText");
            }
            "drawImage" => {
                if !matches!(a.len(), 2 | 4 | 8) {
                    return false;
                }
                let Some(src_id) = op.id else { return false };
                let source_clean = match op.s.as_deref() {
                    Some("canvas") if src_id == current_id => true,
                    Some("canvas") => self
                        .surfaces
                        .get(&src_id)
                        .map(|s| s.origin_clean)
                        .unwrap_or(true),
                    _ => op.oc.unwrap_or(true),
                };
                if !source_clean {
                    surf.origin_clean = false;
                }
                if !source_clean && op.s.as_deref() != Some("canvas") {
                    return true;
                }
                let (src, source_size) = match op.s.as_deref() {
                    Some("canvas") if src_id == current_id => {
                        let src = surf.ensure_raster();
                        let size = pixmap_size(&src);
                        (src, size)
                    }
                    // A context-less canvas has transparent pixels; share a 1×1
                    // transparent pixmap scaled to logical size so destructive
                    // composites cover the rect without a full-size allocation.
                    Some("canvas") => match self.snapshot_canvas(src_id) {
                        Some(src) => {
                            let size = pixmap_size(&src);
                            (src, size)
                        }
                        None => {
                            let (w, h) = (op.sw.unwrap_or(300), op.sh.unwrap_or(150));
                            if w == 0 || h == 0 || w > MAX_CANVAS_DIM || h > MAX_CANVAS_DIM {
                                return false;
                            }
                            (self.transparent_pixmap(), (w as f64, h as f64))
                        }
                    },
                    _ => match self.resolve_image_pixmap(src_id, resolve_image) {
                        Some(src) => {
                            let size = pixmap_size(&src);
                            (src, size)
                        }
                        None => return false,
                    },
                };
                surf.draw_image(src, source_size, a);
            }
            _ => return false,
        }
        true
    }

    fn build_style(
        &mut self,
        current_id: u32,
        surf: &mut CanvasSurface,
        spec: &StyleSpec,
        resolve_image: &mut dyn FnMut(u32) -> Option<ResolvedImage>,
    ) -> Option<StyleData> {
        let v = |i: usize| spec.v.get(i).copied().unwrap_or(0.0);
        match spec.k.as_str() {
            "color" => {
                let css = spec.c.as_deref()?;
                let color = parse_canvas_color(css)?;
                Some(StyleData::Solid(color))
            }
            "linear" | "radial" | "conic" => {
                // peniko requires ascending offsets, while Canvas keeps the
                // insertion order of equal offsets, so sort stably.
                let mut sorted: Vec<ColorStop> = spec
                    .stops
                    .iter()
                    .filter(|(off, _)| off.is_finite())
                    .filter_map(|(off, css)| {
                        let c = parse_canvas_color(css)?;
                        Some(ColorStop {
                            offset: *off as f32,
                            color: c.into(),
                        })
                    })
                    .collect();
                sorted.sort_by(|a, b| a.offset.total_cmp(&b.offset));
                let stops = ColorStops(sorted.into());
                if stops.is_empty() {
                    return Some(StyleData::Solid(AlphaColor::new([0.0, 0.0, 0.0, 0.0])));
                }
                let transparent = StyleData::Solid(AlphaColor::new([0.0, 0.0, 0.0, 0.0]));
                let mut extend = Extend::Pad;
                let kind = match spec.k.as_str() {
                    "linear" => {
                        let (x0, y0, x1, y1) = (v(0), v(1), v(2), v(3));
                        if ![x0, y0, x1, y1].iter().all(|c| c.is_finite()) || (x0 == x1 && y0 == y1)
                        {
                            return Some(transparent);
                        }
                        GradientKind::Linear(LinearGradientPosition {
                            start: Point::new(x0, y0),
                            end: Point::new(x1, y1),
                        })
                    }
                    "radial" => {
                        let (sx, sy, sr, ex, ey, er) = (v(0), v(1), v(2), v(3), v(4), v(5));
                        if ![sx, sy, sr, ex, ey, er].iter().all(|c| c.is_finite()) {
                            return Some(transparent);
                        }
                        // A radial gradient whose two circles coincide has no
                        // direction to interpolate along and paints nothing.
                        if sx == ex && sy == ey && sr == er {
                            return Some(transparent);
                        }
                        GradientKind::Radial(RadialGradientPosition {
                            start_center: Point::new(sx, sy),
                            start_radius: sr as f32,
                            end_center: Point::new(ex, ey),
                            end_radius: er as f32,
                        })
                    }
                    _ => {
                        if ![v(0), v(1), v(2)].iter().all(|c| c.is_finite()) {
                            return Some(transparent);
                        }
                        // A conic gradient repeats around its centre: angles
                        // before `start_angle` wrap to the end of the ramp.
                        extend = Extend::Repeat;
                        GradientKind::Sweep(SweepGradientPosition {
                            center: Point::new(v(1), v(2)),
                            start_angle: v(0) as f32,
                            end_angle: (v(0) + consts::TAU) as f32,
                        })
                    }
                };
                Some(StyleData::Gradient(Gradient {
                    kind,
                    extend,
                    stops,
                    // Canvas interpolates legacy sRGB stops in sRGB, but a
                    // stop in a modern color space switches the ramp to
                    // Oklab, matching CSS color interpolation.
                    interpolation_cs: gradient_interpolation_space(&spec.stops),
                    // Canvas interpolates gradient stops without premultiplying,
                    // so a transparent stop keeps leaking its colour.
                    interpolation_alpha_space: InterpolationAlphaSpace::Unpremultiplied,
                    ..Gradient::default()
                }))
            }
            "pattern" => {
                let src_id = spec.id?;
                let source_clean = match spec.rep.as_deref() {
                    Some(r) if r.starts_with("canvas") && src_id == current_id => true,
                    Some(r) if r.starts_with("canvas") => self
                        .surfaces
                        .get(&src_id)
                        .map(|s| s.origin_clean)
                        .unwrap_or(true),
                    _ => spec.oc.unwrap_or(true),
                };
                if !source_clean {
                    surf.origin_clean = false;
                }
                let is_canvas_src = spec.rep.as_deref().is_some_and(|r| r.starts_with("canvas"));
                if !source_clean && !is_canvas_src {
                    return None;
                }
                let pixmap = match spec.rep.as_deref() {
                    Some(r) if r.starts_with("canvas") && src_id == current_id => {
                        Some(surf.ensure_raster())
                    }
                    // A canvas that never had a context still produces a pattern;
                    // it paints as transparent rather than leaving the previous
                    // fill style in place.
                    Some(r) if r.starts_with("canvas") => Some(
                        self.snapshot_canvas(src_id)
                            .unwrap_or_else(transparent_pixmap),
                    ),
                    _ => self.resolve_image_pixmap(src_id, resolve_image),
                }?;
                let repetition = spec
                    .rep
                    .as_deref()
                    .and_then(|r| r.split(':').nth(1))
                    .unwrap_or("repeat");
                let (x_extend, y_extend) = match repetition {
                    "repeat-x" => (Extend::Repeat, Extend::Pad),
                    "repeat-y" => (Extend::Pad, Extend::Repeat),
                    "no-repeat" => (Extend::Pad, Extend::Pad),
                    _ => (Extend::Repeat, Extend::Repeat),
                };
                Some(StyleData::Pattern {
                    pixmap,
                    x_extend,
                    y_extend,
                })
            }
            _ => None,
        }
    }

    fn snapshot_canvas(&mut self, node_id: u32) -> Option<Arc<Pixmap>> {
        let surf = self.surfaces.get_mut(&node_id)?;
        Some(surf.ensure_raster())
    }

    pub fn put_image_data(
        &mut self,
        node_id: u32,
        dx: f64,
        dy: f64,
        w: u32,
        h: u32,
        rgba: Vec<u8>,
    ) {
        let surf = self
            .surfaces
            .entry(node_id)
            .or_insert_with(|| CanvasSurface::new(300, 150));
        surf.put_image_data(dx, dy, w, h, rgba);
    }

    pub fn get_image_data(&mut self, node_id: u32, sx: i64, sy: i64, sw: u32, sh: u32) -> Vec<u8> {
        let Some(surf) = self.surfaces.get_mut(&node_id) else {
            return vec![0u8; (sw as usize) * (sh as usize) * 4];
        };
        if !surf.origin_clean {
            // Defense in depth: the shim throws SecurityError first, but a
            // tainted surface must never return its pixels from this layer.
            return vec![0u8; (sw as usize) * (sh as usize) * 4];
        }
        let (cw, ch) = (surf.width as i64, surf.height as i64);
        let mut out = vec![0u8; (sw as usize) * (sh as usize) * 4];
        if let Some(plane) = &surf.verbatim_plane {
            for row in 0..sh as i64 {
                let src_y = sy + row;
                if src_y < 0 || src_y >= ch {
                    continue;
                }
                for col in 0..sw as i64 {
                    let src_x = sx + col;
                    if src_x < 0 || src_x >= cw {
                        continue;
                    }
                    let si = (((src_y * cw + src_x) * 4) as usize).min(plane.len() - 4);
                    let di = ((row * sw as i64 + col) * 4) as usize;
                    out[di..di + 4].copy_from_slice(&plane[si..si + 4]);
                }
            }
            return out;
        }
        let pixmap = surf.ensure_raster();
        let data = pixmap.data();
        let col0 = (-sx).clamp(0, sw as i64);
        let col1 = (cw - sx).clamp(col0, sw as i64);
        if col0 == col1 {
            return out;
        }
        for row in 0..sh as i64 {
            let src_y = sy + row;
            if src_y < 0 || src_y >= ch {
                continue;
            }
            let si = (src_y * cw + sx + col0) as usize;
            let di = ((row * sw as i64 + col0) * 4) as usize;
            let n = (col1 - col0) as usize;
            unpremultiply_into(&mut out[di..di + n * 4], &data[si..si + n]);
        }
        out
    }

    pub fn flush(&mut self, node_id: u32) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let surf = self.surfaces.get_mut(&node_id)?;
        if !surf.dirty {
            return None;
        }
        if surf.reset_pending && surf.op_count == 0 && surf.verbatim_plane.is_none() {
            surf.reset_pending = false;
            return None;
        }
        surf.reset_pending = false;
        surf.dirty = false;
        if let Some(plane) = &surf.verbatim_plane {
            return Some((surf.width, surf.height, plane.clone()));
        }
        let rgba = surf.render_rgba();
        Some((surf.width, surf.height, Arc::new(rgba)))
    }

    pub fn encode_png(&mut self, node_id: u32) -> Vec<u8> {
        let Some(surf) = self.surfaces.get_mut(&node_id) else {
            return Vec::new();
        };
        if !surf.origin_clean {
            // Defense in depth: never encode the pixels of a tainted surface.
            return Vec::new();
        }
        let (w, h) = (surf.width, surf.height);
        if let Some(plane) = &surf.verbatim_plane {
            return encode_png(plane, w, h).unwrap_or_default();
        }
        if surf.raster_cache.is_some() {
            let rgba = surf.render_rgba();
            return encode_png(&rgba, w, h).unwrap_or_default();
        }
        let mut pixmap = surf.render_pixmap();
        for px in pixmap.data_mut() {
            let [r, g, b, a] = unpremultiply(*px);
            *px = PremulRgba8 { r, g, b, a };
        }
        encode_png(pixmap.data_as_u8_slice(), w, h).unwrap_or_default()
    }

    pub fn is_point_in_path(&mut self, node_id: u32, x: f64, y: f64, even_odd: bool) -> bool {
        let Some(surf) = self.surfaces.get_mut(&node_id) else {
            return false;
        };
        // The path holds device-space points and the query point is already in
        // canvas space. A singular transform applied after the path was built
        // must not invalidate it; a path built under a singular transform
        // collapses to a point and is rejected by the degenerate-segment skip.
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        path_contains_point(&surf.path, Point::new(x, y), even_odd)
    }

    pub fn is_point_in_stroke(&mut self, node_id: u32, x: f64, y: f64) -> bool {
        let Some(surf) = self.surfaces.get_mut(&node_id) else {
            return false;
        };
        if !x.is_finite() || !y.is_finite() || surf.path.elements().is_empty() {
            return false;
        }
        // The stroke expander measures the pen in user space, but `surf.path`
        // holds device-space points. Map the path back, expand it there, then
        // return the outline to device space for the hit test.
        let transform = surf.state.transform;
        let determinant = transform.determinant();
        if !transform.is_finite() || determinant == 0.0 {
            return false;
        }
        let inverse = transform.inverse();
        if !inverse.is_finite() {
            return false;
        }
        // A dash pattern whose period is zero or non-finite would make kurbo
        // emit an unbounded number of dashes, and so would a long path with a
        // tiny period. Fall back to a solid stroke in both cases.
        let user_path = inverse * &surf.path;
        let mut stroke = surf.state.stroke.clone();
        if !stroke.dash_pattern.is_empty() {
            let period: f64 = stroke.dash_pattern.iter().copied().sum();
            let estimated_len = path_chord_length(&user_path);
            let too_many_dashes = !period.is_finite()
                || period < 1e-3
                || !estimated_len.is_finite()
                || estimated_len / period > MAX_STROKE_DASHES;
            if too_many_dashes {
                stroke.dash_pattern.clear();
            }
        }
        // The tolerance is in user-space units; divide it by the transform
        // scale so the flattening error stays roughly constant in device space.
        let scale_norm = determinant.abs().sqrt().max(1.0);
        let tolerance = (0.1 / scale_norm).clamp(1e-4, 0.1);
        let outline = kurbo::stroke(
            &user_path,
            &stroke,
            &kurbo::StrokeOpts::default(),
            tolerance,
        );
        let device_outline = transform * outline;
        path_contains_point(&device_outline, Point::new(x, y), false)
    }

    pub fn release(&mut self, node_id: u32) {
        self.surfaces.remove(&node_id);
        if let Some(e) = self.image_cache.remove(&node_id) {
            self.image_cache_bytes = self.image_cache_bytes.saturating_sub(e.bytes);
        }
    }

    pub fn is_origin_clean(&self, node_id: u32) -> bool {
        self.surfaces
            .get(&node_id)
            .map(|s| s.origin_clean)
            .unwrap_or(true)
    }

    fn resolve_image_pixmap(
        &mut self,
        src_id: u32,
        resolve_image: &mut dyn FnMut(u32) -> Option<ResolvedImage>,
    ) -> Option<Arc<Pixmap>> {
        let resolved = resolve_image(src_id)?;
        let id = resolved.rgba.id();
        let tick = {
            self.image_cache_clock += 1;
            self.image_cache_clock
        };
        if let Some(entry) = self.image_cache.get_mut(&src_id) {
            if entry.rgba_id == id {
                entry.last_used = tick;
                return Some(entry.pixmap.clone());
            }
        }
        let pixmap = Arc::new(pixmap_from_straight_rgba(
            resolved.width,
            resolved.height,
            resolved.rgba.data(),
        )?);
        let bytes = pixmap.data().len() * 4;
        if let Some(prev) = self.image_cache.insert(
            src_id,
            ImageCacheEntry {
                rgba_id: id,
                pixmap: pixmap.clone(),
                bytes,
                last_used: tick,
            },
        ) {
            self.image_cache_bytes = self.image_cache_bytes.saturating_sub(prev.bytes);
        }
        self.image_cache_bytes += bytes;
        self.evict_image_cache(src_id);
        Some(pixmap)
    }

    fn evict_image_cache(&mut self, keep: u32) {
        while self.image_cache_bytes > MAX_IMAGE_CACHE_BYTES {
            let victim = self
                .image_cache
                .iter()
                .filter(|(k, _)| **k != keep)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| *k);
            let Some(v) = victim else { break };
            if let Some(e) = self.image_cache.remove(&v) {
                self.image_cache_bytes = self.image_cache_bytes.saturating_sub(e.bytes);
            }
        }
    }
}

fn fill_rule(s: Option<&str>) -> Fill {
    match s {
        Some("evenodd") => Fill::EvenOdd,
        _ => Fill::NonZero,
    }
}

/// Clamp a point to the finite range that leaves coordinate differences
/// representable.
fn clamp_point(p: Point) -> Point {
    const LIMIT: f64 = 1.0e300;
    Point::new(p.x.clamp(-LIMIT, LIMIT), p.y.clamp(-LIMIT, LIMIT))
}

/// The winding number of the already-closed `path` around `p`, using the
/// caller's `finite` scan. kurbo subdivides segments as `p0 + t * (p1 - p0)`,
/// so an infinite device coordinate becomes `NaN`; clamping the unrepresentable
/// points keeps the topology the fill saw.
fn winding_number_closed(path: &BezPath, finite: bool, p: Point) -> i32 {
    if finite {
        return path.winding(p);
    }
    let mut bounded = BezPath::new();
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(q) => bounded.move_to(clamp_point(q)),
            PathEl::LineTo(q) => bounded.line_to(clamp_point(q)),
            PathEl::QuadTo(q1, q2) => bounded.quad_to(clamp_point(q1), clamp_point(q2)),
            PathEl::CurveTo(q1, q2, q3) => {
                bounded.curve_to(clamp_point(q1), clamp_point(q2), clamp_point(q3));
            }
            PathEl::ClosePath => bounded.close_path(),
        }
    }
    bounded.winding(p)
}

/// Canvas fills and stroke hit tests treat every subpath as closed, but a built
/// path can leave them open. Insert the missing `ClosePath` elements so the
/// winding and edge tests see the edges the fill would draw.
fn close_all_subpaths(path: &BezPath) -> BezPath {
    let mut closed = BezPath::new();
    let mut subpath_start: Option<Point> = None;
    let mut last: Option<Point> = None;
    let mut open = false;
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                if open && subpath_start != last {
                    closed.close_path();
                }
                closed.move_to(p);
                subpath_start = Some(p);
                last = Some(p);
                open = true;
            }
            PathEl::LineTo(p) => {
                closed.line_to(p);
                last = Some(p);
                open = true;
            }
            PathEl::QuadTo(p1, p2) => {
                closed.quad_to(p1, p2);
                last = Some(p2);
                open = true;
            }
            PathEl::CurveTo(p1, p2, p3) => {
                closed.curve_to(p1, p2, p3);
                last = Some(p3);
                open = true;
            }
            PathEl::ClosePath => {
                closed.close_path();
                last = subpath_start;
                open = false;
            }
        }
    }
    if open && subpath_start != last {
        closed.close_path();
    }
    closed
}

/// Sum of the segment chord lengths, which bounds how many dashes a stroke
/// expansion of `path` can emit.
fn path_chord_length(path: &BezPath) -> f64 {
    let mut total = 0.0;
    for seg in path.segments() {
        let (start, end) = match seg {
            PathSeg::Line(line) => (line.p0, line.p1),
            PathSeg::Quad(quad) => (quad.p0, quad.p2),
            PathSeg::Cubic(cubic) => (cubic.p0, cubic.p3),
        };
        total += start.distance(end);
    }
    total
}

/// Whether `p` is inside `path` or on its edge, using the non-zero rule unless
/// `even_odd` selects the even-odd rule.
fn path_contains_point(path: &BezPath, p: Point, even_odd: bool) -> bool {
    // Canvas fills and stroke hit tests treat every subpath as closed, so close
    // them once and share the result between the winding and edge checks.
    let closed = close_all_subpaths(path);
    // A path built under an enormous transform has unrepresentable device
    // points; `winding_number_closed` clamps them, but the bounding box and
    // edge tests cannot, so only the interior check applies to such a path.
    let finite = closed.is_finite();
    let w = winding_number_closed(&closed, finite, p);
    if even_odd {
        if w % 2 != 0 {
            return true;
        }
    } else if w != 0 {
        return true;
    }
    // The HTML Canvas 2D spec counts points on the path itself as inside,
    // while the winding number only reports enclosed regions.
    const EDGE_EPSILON_SQ: f64 = 1e-9;
    let reach = EDGE_EPSILON_SQ.sqrt();
    if !finite {
        return false;
    }
    if !closed.bounding_box().inflate(reach, reach).contains(p) {
        return false;
    }
    return closed.segments().any(|seg| {
        // A path built under a singular transform collapses every segment
        // onto one point; it encloses no area and has no edge to hit.
        let degenerate = match seg {
            PathSeg::Line(line) => line.p0.distance_squared(line.p1) == 0.0,
            _ => {
                let bb = seg.bounding_box();
                bb.width() == 0.0 && bb.height() == 0.0
            }
        };
        if degenerate {
            return false;
        }
        let nearest = seg.nearest(p, 1e-6);
        nearest.distance_sq.is_finite() && nearest.distance_sq <= EDGE_EPSILON_SQ
    });
}

static UNPREMULTIPLY: LazyLock<Box<[[u8; 256]]>> = LazyLock::new(|| {
    (0..256u32)
        .map(|a| {
            let mut row = [0u8; 256];
            for c in 0..256u32 {
                row[c as usize] = if a == 0 || a == 255 {
                    c as u8
                } else {
                    ((c * 255 + a / 2) / a).min(255) as u8
                };
            }
            row
        })
        .collect()
});

fn unpremultiply_with(table: &[[u8; 256]], px: PremulRgba8) -> [u8; 4] {
    let row = &table[px.a as usize];
    [
        row[px.r as usize],
        row[px.g as usize],
        row[px.b as usize],
        px.a,
    ]
}

fn unpremultiply(px: PremulRgba8) -> [u8; 4] {
    unpremultiply_with(&UNPREMULTIPLY, px)
}

fn unpremultiply_into(out: &mut [u8], src: &[PremulRgba8]) {
    let table: &[[u8; 256]] = &UNPREMULTIPLY;
    let (out_blocks, out_remainder) = out.as_chunks_mut::<16>();
    let (src_blocks, src_remainder) = src.as_chunks::<4>();
    for (out_block, src_block) in out_blocks.iter_mut().zip(src_blocks) {
        let pass = src_block.iter().all(|p| matches!(p.a, 0 | 255));
        for (o, p) in out_block.as_chunks_mut::<4>().0.iter_mut().zip(src_block) {
            o.copy_from_slice(&if pass {
                [p.r, p.g, p.b, p.a]
            } else {
                unpremultiply_with(table, *p)
            });
        }
    }
    for (o, p) in out_remainder
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src_remainder)
    {
        o.copy_from_slice(&unpremultiply_with(table, *p));
    }
}

fn transparent_pixmap() -> Arc<Pixmap> {
    Arc::new(Pixmap::from_parts(
        vec![0u8; 4],
        1,
        1,
        PixelMetadata::new(ImageAlphaType::AlphaPremultiplied, true),
    ))
}

fn pixmap_size(pixmap: &Pixmap) -> (f64, f64) {
    (pixmap.width() as f64, pixmap.height() as f64)
}

fn pixmap_from_straight_rgba(w: u32, h: u32, rgba: &[u8]) -> Option<Pixmap> {
    if w == 0 || h == 0 || w > MAX_CANVAS_DIM || h > MAX_CANVAS_DIM {
        return None;
    }
    let expected = (w as usize) * (h as usize) * 4;
    if rgba.len() != expected {
        return None;
    }
    // Premultiply here, rounding to nearest: `Pixmap::from_parts` would
    // round with `(c * a + 255) >> 8` and shift putImageData bytes.
    let mut data = Vec::with_capacity(expected);
    let mut may_have_transparency = false;
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3] as u32;
        let pm = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        data.extend_from_slice(&[pm(px[0]), pm(px[1]), pm(px[2]), px[3]]);
        may_have_transparency |= px[3] != 255;
    }
    Some(Pixmap::from_parts(
        data,
        w as u16,
        h as u16,
        PixelMetadata::new(ImageAlphaType::AlphaPremultiplied, may_have_transparency),
    ))
}

fn parse_composite(s: &str) -> Option<BlendMode> {
    let m = |mix, compose| Some(BlendMode::new(mix, compose));
    match s {
        "source-over" => m(Mix::Normal, Compose::SrcOver),
        "source-in" => m(Mix::Normal, Compose::SrcIn),
        "source-out" => m(Mix::Normal, Compose::SrcOut),
        "source-atop" => m(Mix::Normal, Compose::SrcAtop),
        "destination-over" => m(Mix::Normal, Compose::DestOver),
        "destination-in" => m(Mix::Normal, Compose::DestIn),
        "destination-out" => m(Mix::Normal, Compose::DestOut),
        "destination-atop" => m(Mix::Normal, Compose::DestAtop),
        "lighter" => m(Mix::Normal, Compose::Plus),
        "copy" => m(Mix::Normal, Compose::Copy),
        "clear" => m(Mix::Normal, Compose::Clear),
        "xor" => m(Mix::Normal, Compose::Xor),
        "multiply" => m(Mix::Multiply, Compose::SrcOver),
        "screen" => m(Mix::Screen, Compose::SrcOver),
        "overlay" => m(Mix::Overlay, Compose::SrcOver),
        "darken" => m(Mix::Darken, Compose::SrcOver),
        "lighten" => m(Mix::Lighten, Compose::SrcOver),
        "color-dodge" => m(Mix::ColorDodge, Compose::SrcOver),
        "color-burn" => m(Mix::ColorBurn, Compose::SrcOver),
        "hard-light" => m(Mix::HardLight, Compose::SrcOver),
        "soft-light" => m(Mix::SoftLight, Compose::SrcOver),
        "difference" => m(Mix::Difference, Compose::SrcOver),
        "exclusion" => m(Mix::Exclusion, Compose::SrcOver),
        "hue" => m(Mix::Hue, Compose::SrcOver),
        "saturation" => m(Mix::Saturation, Compose::SrcOver),
        "color" => m(Mix::Color, Compose::SrcOver),
        "luminosity" => m(Mix::Luminosity, Compose::SrcOver),
        _ => None,
    }
}

/// CSS system color keywords resolve to UA-defined values; Canvas accepts them
/// as `<color>`, but the `color` crate only knows the named colors.
const SYSTEM_COLORS: &[(&str, &str)] = &[
    ("AccentColor", "#0075ff"),
    ("AccentColorText", "#ffffff"),
    ("ActiveBorder", "#ffffff"),
    ("ActiveCaption", "#cccccc"),
    ("ActiveText", "#ff0000"),
    ("AppWorkspace", "#ffffff"),
    ("Background", "#6363ce"),
    ("ButtonBorder", "#767676"),
    ("ButtonFace", "#efefef"),
    ("ButtonHighlight", "#ffffff"),
    ("ButtonShadow", "#a0a0a0"),
    ("ButtonText", "#000000"),
    ("Canvas", "#ffffff"),
    ("CanvasText", "#000000"),
    ("CaptionText", "#000000"),
    ("Field", "#ffffff"),
    ("FieldText", "#000000"),
    ("GrayText", "#808080"),
    ("Highlight", "#b5d5ff"),
    ("HighlightText", "#000000"),
    ("InactiveBorder", "#ffffff"),
    ("InactiveCaption", "#cccccc"),
    ("InactiveCaptionText", "#7f7f7f"),
    ("InfoBackground", "#ffffe1"),
    ("InfoText", "#000000"),
    ("LinkText", "#0000ee"),
    ("Mark", "#ffff00"),
    ("MarkText", "#000000"),
    ("Menu", "#f7f7f7"),
    ("MenuText", "#000000"),
    ("Scrollbar", "#c8c8c8"),
    ("SelectedItem", "#b5d5ff"),
    ("SelectedItemText", "#000000"),
    ("ThreeDDarkShadow", "#696969"),
    ("ThreeDFace", "#efefef"),
    ("ThreeDHighlight", "#ffffff"),
    ("ThreeDLightShadow", "#e3e3e3"),
    ("ThreeDShadow", "#a0a0a0"),
    ("VisitedText", "#551a8b"),
    ("Window", "#ffffff"),
    ("WindowFrame", "#cccccc"),
    ("WindowText", "#000000"),
];

fn system_color(css: &str) -> Option<&'static str> {
    SYSTEM_COLORS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(css))
        .map(|(_, value)| *value)
}

/// Normalize inputs the `color` crate rejects but Canvas accepts: the SVG
/// `grey` spelling, CSS system colors, and an unclosed `rgb(...)`/`hsl(...)`
/// function at EOF. Returns `None` for strings that must stay invalid (mixed
/// percentage/number `rgb()` channels and non-percentage legacy `hsl()`).
fn normalize_css_color_input(css: &str) -> Option<String> {
    let trimmed = css.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(value) = system_color(trimmed) {
        return Some(value.to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.chars().all(|c| c.is_ascii_alphabetic()) && lower.ends_with("grey") {
        return Some(format!("{}gray", &lower[..lower.len() - 4]));
    }
    let is_function = [
        "rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color(",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix));
    if !is_function {
        return Some(lower);
    }
    let mut out = lower;
    let opens = out.matches('(').count();
    let closes = out.matches(')').count();
    if opens > closes {
        out.push_str(&")".repeat(opens - closes));
    }
    if (out.starts_with("rgb(") || out.starts_with("rgba(")) && mixed_rgb_percentages(&out) {
        return None;
    }
    if out.starts_with("hsl(") || out.starts_with("hsla(") {
        return normalize_legacy_hsl(&out);
    }
    Some(out)
}

/// `color` 0.3.3 only sees a legacy `hsl()` comma when it directly follows the
/// previous argument, so strip the whitespace around each separator. Legacy
/// syntax also requires percentages for saturation and lightness.
fn normalize_legacy_hsl(css: &str) -> Option<String> {
    let (Some(open), Some(close)) = (css.find('('), css.rfind(')')) else {
        return None;
    };
    if close <= open {
        return None;
    }
    let inner = &css[open + 1..close];
    if !inner.contains(',') {
        return Some(css.to_string());
    }
    let args: Vec<&str> = inner.split(',').map(str::trim).collect();
    if args.len() != 3 && args.len() != 4 {
        return None;
    }
    if !args[1].ends_with('%') || !args[2].ends_with('%') {
        return None;
    }
    Some(format!("{}({})", &css[..open], args.join(", ")))
}

/// `rgb(100%, 0, 0)` mixes percentage and number channels, which CSS rejects.
fn mixed_rgb_percentages(s: &str) -> bool {
    let (Some(open), Some(close)) = (s.find('('), s.rfind(')')) else {
        return false;
    };
    if close <= open {
        return false;
    }
    let inner = &s[open + 1..close];
    let color_part = inner.split('/').next().unwrap_or(inner);
    let mut seen_percent = false;
    let mut seen_number = false;
    for part in color_part
        .split([',', ' '])
        .filter(|p| !p.is_empty())
        .take(3)
    {
        if part.ends_with('%') {
            seen_percent = true;
        } else if part
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
        {
            seen_number = true;
        }
    }
    seen_percent && seen_number
}

/// CSS functions whose computed value is not a legacy sRGB colour. Inputs in
/// these forms keep their modern serialization instead of collapsing to hex.
fn is_modern_color_syntax(css: &str) -> bool {
    let lower = css.trim().to_ascii_lowercase();
    const MODERN_PREFIXES: &[&str] = &[
        "color(",
        "color-mix(",
        "lab(",
        "lch(",
        "oklab(",
        "oklch(",
        "light-dark(",
        "contrast-color(",
    ];
    if MODERN_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }
    // Relative colour syntax: `<function>(from <origin> ...)`.
    lower.contains("from ") || lower.contains("from(")
}

/// Parse a standalone `<color>` through Stylo, the parser the style system
/// already uses. `parse_and_compute` keeps `currentcolor` symbolic, so the
/// caller resolves it against the canvas element's computed colour.
fn parse_computed_css_color(css: &str) -> Option<ComputedColor> {
    crate::style::cssom::init_style_prefs();
    let url = url::Url::parse("about:kitesurf-canvas-color").ok()?;
    let url_data = UrlExtraData::from(url);
    let context = ParserContext::new(
        Origin::Author,
        &url_data,
        None,
        ParsingMode::DEFAULT,
        QuirksMode::NoQuirks,
        Default::default(),
        None,
        None,
        Default::default(),
    );
    let mut input = cssparser::Parser::new(css);
    SpecifiedColor::parse_and_compute(&context, &mut input, None).ok()
}

fn parse_modern_css_color(css: &str) -> Option<StyleAbsoluteColor> {
    let computed = parse_computed_css_color(css)?;
    Some(computed.resolve_to_absolute(&StyleAbsoluteColor::BLACK))
}

/// Canvas gradients interpolate legacy sRGB stops in sRGB. A stop serialized
/// in a modern color space (`color()`, `oklab()`, ...) switches the ramp to
/// Oklab, which is CSS's default interpolation space for non-legacy colors.
fn gradient_interpolation_space(stops: &[(f64, String)]) -> ColorSpaceTag {
    let legacy = stops.iter().all(|(_, css)| {
        let css = css.trim_start().to_ascii_lowercase();
        (css.starts_with('#') || css.starts_with("rgb(") || css.starts_with("rgba("))
            && !css.contains("from ")
    });
    if legacy {
        ColorSpaceTag::Srgb
    } else {
        ColorSpaceTag::Oklab
    }
}

/// Resolve any canvas colour string to an sRGB value for painting. Legacy
/// syntax keeps the fast `color` crate path; `color-mix()`, relative colours
/// and other modern syntaxes go through Stylo.
fn parse_canvas_color(css: &str) -> Option<AlphaColor<Srgb>> {
    let normalized = normalize_css_color_input(css)?;
    if !is_modern_color_syntax(&normalized) {
        if let Ok(color) = parse_color(&normalized) {
            return Some(color.to_alpha_color::<Srgb>());
        }
    }
    let color = parse_modern_css_color(&normalized)?;
    let srgb = color.to_color_space(StyleColorSpace::Srgb);
    let [r, g, b, a] = *srgb.raw_components();
    Some(AlphaColor::new([r, g, b, a]))
}

fn serialize_legacy_color([r, g, b, a]: [f32; 4]) -> String {
    let to8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    if a >= 1.0 {
        format!("#{:02x}{:02x}{:02x}", to8(r), to8(g), to8(b))
    } else {
        let mut alpha = format!("{:.3}", a.clamp(0.0, 1.0));
        while alpha.ends_with('0') {
            alpha.pop();
        }
        if alpha.ends_with('.') {
            alpha.pop();
        }
        format!("rgba({}, {}, {}, {})", to8(r), to8(g), to8(b), alpha)
    }
}

fn serialize_modern_css_color(css: &str) -> Option<String> {
    let color = parse_modern_css_color(css)?;
    // Only the legacy syntax flag (set for rgb/hsl/hwb without an origin)
    // collapses to hex; relative hsl() and other non-legacy values keep the
    // CSS serialization, which converts them to sRGB for canvas.
    if color.flags.contains(StyleColorFlags::IS_LEGACY_SRGB) {
        let srgb = color.into_srgb_legacy();
        return Some(serialize_legacy_color(*srgb.raw_components()));
    }
    let mut out = String::new();
    color
        .to_css(&mut CssWriter::new(&mut out))
        .ok()
        .map(|_| out)
}

pub fn serialize_css_color(css: &str) -> Option<String> {
    let normalized = normalize_css_color_input(css)?;
    if is_modern_color_syntax(&normalized) {
        return serialize_modern_css_color(&normalized);
    }
    match parse_color(&normalized) {
        Ok(color) => Some(serialize_legacy_color(
            color.to_alpha_color::<Srgb>().components,
        )),
        // Inputs the `color` crate rejects but Stylo accepts, such as `none`
        // channels; their resolved legacy syntax still serializes as hex/rgba.
        Err(_) => serialize_modern_css_color(&normalized),
    }
}

fn parse_font_shorthand(s: &str) -> Option<FontSpec> {
    let mut weight = 400.0f32;
    let mut italic = false;
    let mut small_caps = false;
    let mut size_px: Option<f32> = None;
    let mut family = String::new();
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if size_px.is_none() {
            match tok {
                "italic" | "oblique" => {
                    italic = true;
                    i += 1;
                    continue;
                }
                "bold" => {
                    weight = 700.0;
                    i += 1;
                    continue;
                }
                "bolder" => {
                    weight = 700.0;
                    i += 1;
                    continue;
                }
                "lighter" => {
                    weight = 300.0;
                    i += 1;
                    continue;
                }
                "small-caps" => {
                    small_caps = true;
                    i += 1;
                    continue;
                }
                "normal" => {
                    i += 1;
                    continue;
                }
                _ => {}
            }
            if let Ok(w) = tok.parse::<f32>() {
                if (1.0..=1000.0).contains(&w) {
                    weight = w;
                    i += 1;
                    continue;
                }
            }
            let size_part = tok.split('/').next().unwrap_or(tok);
            if let Some(px) = parse_css_length(size_part) {
                size_px = Some(px);
                i += 1;
                continue;
            }
            return None;
        }
        family = tokens[i..].join(" ");
        break;
    }
    let size_px = size_px?;
    if family.is_empty() {
        return None;
    }
    Some(FontSpec {
        size_px,
        families: strip_unquoted_generic_families(&family),
        weight,
        italic,
        small_caps,
    })
}

/// A bare `generic(...)` is a CSS Fonts 5 generic name, not a family, and this font set has no
/// such generic, so it resolves like an unknown generic instead of matching an `@font-face` that
/// carries that name. A quoted `"generic(...)"` is still a family name.
fn strip_unquoted_generic_families(family: &str) -> String {
    let kept: Vec<&str> = family
        .split(',')
        .map(str::trim)
        .filter(|item| {
            let quoted = item.starts_with('"') || item.starts_with('\'');
            !(!quoted && item.starts_with("generic(") && item.ends_with(')'))
        })
        .collect();
    if kept.is_empty() {
        "sans-serif".to_string()
    } else {
        kept.join(", ")
    }
}

fn parse_css_length(s: &str) -> Option<f32> {
    let units: &[(&str, f32)] = &[
        ("px", 1.0),
        ("pt", 4.0 / 3.0),
        ("rem", 16.0),
        ("em", 16.0),
        ("%", 0.16),
    ];
    for (suffix, factor) in units {
        if let Some(num) = s.strip_suffix(suffix) {
            let v: f32 = num.parse().ok()?;
            if v.is_finite() && v >= 0.0 {
                return Some(v * factor);
            }
        }
    }
    None
}

type Brush = u32;

/// Canvas preprocesses text before shaping: horizontal tab, line feed, form
/// feed and carriage return become U+0020 without collapsing runs, and U+0000
/// is removed entirely.
fn normalize_text(text: &str) -> Cow<'_, str> {
    if !text
        .bytes()
        .any(|b| matches!(b, b'\t' | b'\n' | b'\r' | 0x0c | 0))
    {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .filter(|ch| *ch != '\0')
            .map(|ch| match ch {
                '\t' | '\n' | '\r' | '\u{000C}' => ' ',
                _ => ch,
            })
            .collect(),
    )
}

fn shape_text(
    font: &FontSpec,
    text: &str,
    lang: &str,
    kerning: bool,
) -> Option<parley::Layout<Brush>> {
    let text = normalize_text(text);
    if text.is_empty() {
        return None;
    }
    let mut fcx = crate::resources::fonts::get_or_init_font_context();
    let mut lcx: parley::LayoutContext<Brush> = parley::LayoutContext::new();
    let mut style = parley::style::TextStyle::<'_, '_, Brush>::default();
    style.font_family = parley::style::FontFamily::Source(Cow::Owned(font.families.clone()));
    style.font_size = font.size_px;
    style.font_weight = parley::style::FontWeight::new(font.weight);
    style.locale = parley::Language::parse(lang).ok();
    if font.italic {
        style.font_style = parley::style::FontStyle::Italic;
    }
    // `small-caps` is the only caps value the `font` shorthand accepts, and
    // `smcp` is the OpenType feature that substitutes the small-cap forms.
    // Disabling kerning turns off the font's `kern` feature.
    let mut features = Vec::with_capacity(2);
    if font.small_caps {
        features.push(parley::style::FontFeature::new(
            parley::setting::Tag::from_bytes(*b"smcp"),
            1,
        ));
    }
    if !kerning {
        features.push(parley::style::FontFeature::new(
            parley::setting::Tag::from_bytes(*b"kern"),
            0,
        ));
    }
    if !features.is_empty() {
        style.font_features = parley::style::FontFeatures::List(Cow::Owned(features));
    }
    let mut tb = lcx.tree_builder(&mut fcx, 1.0, true, &style);
    tb.push_text(&text);
    let (mut layout, _text) = tb.build();
    layout.break_all_lines(None);
    Some(layout)
}

fn layout_font_metrics(layout: &parley::Layout<Brush>, size_px: f32) -> (f32, f32, Option<f32>) {
    for line in layout.lines() {
        for item in line.items() {
            if let parley::layout::PositionedLayoutItem::GlyphRun(gr) = item {
                let m = gr.run().font_metrics();
                return (m.ascent, m.descent, m.x_height);
            }
        }
    }
    (size_px * 0.8, size_px * 0.2, None)
}

/// Splits the em box between its ascent and descent halves. The em box is one
/// font size tall, so a font whose reported metrics sum to something else is
/// scaled to that height; a font with no vertical metrics at all falls back to
/// the usual 80/20 split.
fn em_height_split(ascent: f32, descent: f32, size_px: f32) -> (f32, f32) {
    let total = ascent + descent;
    if total > 0.0 && total.is_finite() {
        let scale = size_px / total;
        (
            finite_metric(ascent * scale),
            finite_metric(descent * scale),
        )
    } else {
        (finite_metric(size_px * 0.8), finite_metric(size_px * 0.2))
    }
}

/// One grapheme cluster: the smallest user-perceived character, with its pen
/// position and ink extents in text-space pixels. `x`/`width` include the
/// letter and word spacing that follows the cluster; the ink extents stay on
/// the glyph positions so the full-text box is unchanged.
struct TextCluster {
    start: usize,
    end: usize,
    x: f32,
    width: f32,
    advance_right: f32,
    ink_left: f32,
    ink_right: f32,
    ink_ascent: f32,
    ink_descent: f32,
    has_glyph: bool,
    has_ink: bool,
    rtl: bool,
    spacing: f32,
}

/// Splits the laid-out glyphs into UAX #29 grapheme clusters and assigns each
/// one its advance and ink box. The shaper may split a grapheme or merge
/// several, so each glyph goes to the cluster containing its text range, which
/// keeps canvas clusters aligned with JavaScript's string indexes.
fn text_clusters(
    layout: &parley::Layout<Brush>,
    text: &str,
    letter_spacing_px: f32,
    word_spacing_px: f32,
) -> Vec<TextCluster> {
    use unicode_segmentation::UnicodeSegmentation;

    let graphemes: Vec<(usize, usize)> = text
        .grapheme_indices(true)
        .map(|(start, grapheme)| (start, start + grapheme.len()))
        .collect();
    let mut clusters: Vec<TextCluster> = graphemes
        .iter()
        .map(|&(start, end)| TextCluster {
            start,
            end,
            x: f32::INFINITY,
            width: 0.0,
            advance_right: f32::NEG_INFINITY,
            ink_left: f32::INFINITY,
            ink_right: f32::NEG_INFINITY,
            ink_ascent: 0.0,
            ink_descent: 0.0,
            has_glyph: false,
            has_ink: false,
            rtl: false,
            spacing: 0.0,
        })
        .collect();
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for line in layout.lines() {
        for item in line.items() {
            let parley::layout::PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let run = glyph_run.run();
            let font = run.font();
            let Ok(font_ref) = skrifa::FontRef::from_index(font.data.as_ref(), font.index) else {
                continue;
            };
            let metrics = skrifa::metrics::GlyphMetrics::new(
                &font_ref,
                skrifa::prelude::Size::new(run.font_size()),
                skrifa::prelude::LocationRef::default(),
            );
            let rtl = run.is_rtl();
            ranges.clear();
            glyph_run.glyph_text_ranges(&mut ranges);
            for (glyph, range) in glyph_run.positioned_glyphs().zip(ranges.iter()) {
                // The grapheme whose start is at or before the glyph's range.
                let index = graphemes
                    .partition_point(|&(start, _)| start <= range.start)
                    .saturating_sub(1);
                let Some(cluster) = clusters.get_mut(index) else {
                    continue;
                };
                cluster.x = cluster.x.min(glyph.x);
                cluster.has_glyph = true;
                cluster.rtl = rtl;
                let advance = metrics
                    .advance_width(skrifa::GlyphId::new(glyph.id))
                    .unwrap_or(0.0);
                cluster.advance_right = cluster.advance_right.max(glyph.x + advance);
                let whitespace = text
                    .get(range.clone())
                    .is_some_and(|s| !s.is_empty() && s.chars().all(char::is_whitespace));
                if whitespace {
                    continue;
                }
                let Some(bounds) = metrics.bounds(skrifa::GlyphId::new(glyph.id)) else {
                    continue;
                };
                cluster.ink_left = cluster.ink_left.min(glyph.x + bounds.x_min);
                cluster.ink_right = cluster.ink_right.max(glyph.x + bounds.x_max);
                cluster.ink_ascent = cluster.ink_ascent.max(bounds.y_max);
                cluster.ink_descent = cluster.ink_descent.max(-bounds.y_min);
                cluster.has_ink = true;
            }
        }
    }
    // A grapheme the shaper did not emit (a zero-width joiner that folded into
    // the previous glyph) still occupies the pen position its predecessor
    // reached, so it stays in the list with a zero advance.
    let mut pen = 0.0;
    for cluster in &mut clusters {
        if cluster.has_glyph {
            pen = cluster.advance_right;
        } else {
            cluster.x = pen;
        }
    }
    // Visual order makes the advance of one cluster the distance to the next
    // pen position, which is where kerning shows up.
    clusters.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(core::cmp::Ordering::Equal));
    for i in 0..clusters.len() {
        let base_width = match clusters.get(i + 1) {
            Some(next) => next.x - clusters[i].x,
            // The last cluster reaches the layout's advance, which is the same
            // value `width` reports.
            None => layout.full_width() - clusters[i].x,
        };
        let chars = text
            .get(clusters[i].start..clusters[i].end)
            .map_or(0, |s| s.chars().count());
        let separators = text
            .get(clusters[i].start..clusters[i].end)
            .map_or(0, word_separator_count);
        let spacing = letter_spacing_px * chars as f32 + word_spacing_px * separators as f32;
        clusters[i].width = base_width.max(0.0) + spacing;
        clusters[i].spacing = spacing;
    }
    // Letter spacing widens the run from its anchor: after every character in
    // LTR, and before every character in RTL, so accumulate in that direction.
    let rtl = clusters.first().is_some_and(|cluster| cluster.rtl);
    if rtl {
        let mut spacing_after = 0.0;
        for cluster in clusters.iter_mut().rev() {
            cluster.x -= spacing_after;
            spacing_after += cluster.spacing;
        }
    } else {
        let mut spacing_before = 0.0;
        for cluster in &mut clusters {
            cluster.x += spacing_before;
            spacing_before += cluster.spacing;
        }
    }
    // Callers and the JavaScript side index the text in logical order.
    clusters.sort_by_key(|cluster| cluster.start);
    clusters
}

/// Ink extents of the laid-out glyphs, in text-space pixels relative to the
/// origin: `(left, right, ascent, descent)`. `align` moves the origin across
/// the advance, and `ink_delta` extends the ink past the last glyph. Whitespace
/// glyphs move the pen but their glyph box must not pull the ink back to the origin.
fn text_ink_bounds(
    clusters: &[TextCluster],
    align: Option<&str>,
    advance: f32,
    ink_delta: f32,
) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_ascent: f32 = 0.0;
    let mut max_descent: f32 = 0.0;
    let mut found = false;
    for cluster in clusters {
        if !cluster.has_ink {
            continue;
        }
        min_x = min_x.min(cluster.ink_left);
        max_x = max_x.max(cluster.ink_right);
        max_ascent = max_ascent.max(cluster.ink_ascent);
        max_descent = max_descent.max(cluster.ink_descent);
        found = true;
    }
    found.then(|| {
        let shift = align_shift(align, advance);
        (
            -min_x - shift,
            max_x + ink_delta + shift,
            max_ascent,
            max_descent,
        )
    })
}

/// The offset from the text origin to the start of the advance for `align`.
fn align_shift(align: Option<&str>, advance: f32) -> f32 {
    match align {
        Some("right") => -advance,
        Some("center") => -advance / 2.0,
        _ => 0.0,
    }
}

/// Parse a canvas `letterSpacing`/`wordSpacing` value to user-space pixels.
/// Resolves `px`, `em`, `cm`, `mm`, `q`, `in`, `pt`, and `pc`, with `em`
/// relative to `em_px`; any other unit yields zero.
fn parse_css_spacing(value: &str, em_px: f32) -> f32 {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() || value == "0" {
        return 0.0;
    }
    let units: &[(&str, f64)] = &[
        ("px", 1.0),
        ("in", 96.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("pt", 96.0 / 72.0),
        ("pc", 16.0),
        ("q", 96.0 / 101.6),
        ("em", f64::from(em_px)),
    ];
    for (suffix, factor) in units {
        let Some(number) = value.strip_suffix(suffix) else {
            continue;
        };
        let Ok(number) = number.parse::<f64>() else {
            continue;
        };
        let px = (number * factor) as f32;
        if number.is_finite() && px.is_finite() {
            return px;
        }
    }
    0.0
}

fn word_separator_count(text: &str) -> usize {
    text.chars()
        .filter(|ch| matches!(ch, ' ' | '\u{0009}' | '\u{00A0}'))
        .count()
}

/// Non-finite metrics would serialize as `NaN`/`inf` and break the JSON
/// `TextMetrics` contract, so replace them with zero. Negative zero is folded
/// too: it serializes as `-0`, which is not the `0` the interface reports.
fn finite_metric(v: f32) -> f32 {
    if v.is_finite() && v != 0.0 {
        v
    } else {
        0.0
    }
}

#[cfg(test)]
pub fn measure_text(text: &str, font_shorthand: &str) -> String {
    measure_text_styled(text, font_shorthand, None, None, None, None, None)
}

pub fn measure_text_styled(
    text: &str,
    font_shorthand: &str,
    letter_spacing: Option<String>,
    word_spacing: Option<String>,
    align: Option<String>,
    lang: Option<String>,
    kerning: Option<String>,
) -> String {
    let font = parse_font_shorthand(font_shorthand).unwrap_or_default();
    let normalized = normalize_text(text);
    let kerning = kerning.as_deref() != Some("none");
    let Some(layout) = shape_text(
        &font,
        &normalized,
        lang.as_deref().unwrap_or_default(),
        kerning,
    ) else {
        return "{\"width\":0,\"actualBoundingBoxLeft\":0,\"actualBoundingBoxRight\":0,\
                \"actualBoundingBoxAscent\":0,\"actualBoundingBoxDescent\":0,\
                \"fontBoundingBoxAscent\":0,\"fontBoundingBoxDescent\":0,\
                \"emHeightAscent\":0,\"emHeightDescent\":0,\"hangingBaseline\":0,\
                \"ideographicBaseline\":0,\"alphabeticBaseline\":0,\
                \"clusters\":[],\"inkDelta\":0}"
            .to_string();
    };
    let letter_spacing_px = letter_spacing
        .as_deref()
        .map_or(0.0, |value| parse_css_spacing(value, font.size_px));
    let word_spacing_px = word_spacing
        .as_deref()
        .map_or(0.0, |value| parse_css_spacing(value, font.size_px));
    let spacing_delta = letter_spacing_px * text.chars().count() as f32
        + word_spacing_px * word_separator_count(text) as f32;
    let width = finite_metric(layout.full_width() + spacing_delta);
    // Letter spacing follows each glyph but the last, so the ink box grows by
    // one fewer spacing step than the advance does.
    let ink_delta = letter_spacing_px * text.chars().count().saturating_sub(1) as f32
        + word_spacing_px * word_separator_count(text) as f32;
    let (ascent, descent, x_height) = layout_font_metrics(&layout, font.size_px);
    let (ascent, descent) = (finite_metric(ascent), finite_metric(descent));
    let x_height = x_height.map(finite_metric);
    // The em box always spans the font size: a font whose ascent and descent
    // do not sum to the em size is normalized, so ascent + descent == size.
    let (em_ascent, em_descent) = em_height_split(ascent, descent, font.size_px);
    // One cluster pass serves both the ink extents and the serialized clusters;
    // spacing only moves the pen, never the ink.
    let clusters = text_clusters(
        &layout,
        normalized.as_ref(),
        letter_spacing_px,
        word_spacing_px,
    );
    let (actual_left, actual_right, actual_ascent, actual_descent) =
        text_ink_bounds(&clusters, align.as_deref(), width, ink_delta).unwrap_or_else(|| {
            let shift = align_shift(align.as_deref(), width);
            (-shift, width + shift, ascent, descent)
        });
    let actual_left = finite_metric(actual_left);
    let actual_right = finite_metric(actual_right);
    let actual_ascent = finite_metric(actual_ascent);
    let actual_descent = finite_metric(actual_descent);
    let hanging = finite_metric(x_height.unwrap_or(ascent * 0.5));
    let ideographic = finite_metric(em_descent * 0.5);
    // JavaScript indexes the text in UTF-16 code units while the shaper reports
    // byte ranges. The normalization keeps every character's UTF-8 length
    // except the removed U+0000, so walking the original text maps each
    // normalized boundary back to the string index the caller passed in.
    let mut byte_to_utf16 = vec![0usize; normalized.len() + 1];
    let mut norm_byte = 0;
    let mut units = 0;
    for ch in text.chars() {
        if ch == '\0' {
            units += 1;
            continue;
        }
        byte_to_utf16[norm_byte] = units;
        norm_byte += ch.len_utf8();
        units += ch.len_utf16();
    }
    byte_to_utf16[normalized.len()] = units;
    let mut clusters_json = String::new();
    for (i, cluster) in clusters.iter().enumerate() {
        if i > 0 {
            clusters_json.push(',');
        }
        let start = byte_to_utf16[cluster.start];
        let end = byte_to_utf16[cluster.end];
        let _ = write!(
            clusters_json,
            "{{\"start\":{start},\"end\":{end},\"x\":{x},\"width\":{w},\
             \"inkLeft\":{ink_left},\"inkRight\":{ink_right},\
             \"inkAscent\":{ink_ascent},\"inkDescent\":{ink_descent},\
             \"ink\":{ink},\"rtl\":{rtl}}}",
            x = finite_metric(cluster.x),
            w = finite_metric(cluster.width),
            ink_left = finite_metric(cluster.ink_left),
            ink_right = finite_metric(cluster.ink_right),
            ink_ascent = finite_metric(cluster.ink_ascent),
            ink_descent = finite_metric(cluster.ink_descent),
            ink = cluster.has_ink,
            rtl = cluster.rtl,
        );
    }
    format!(
        "{{\"width\":{width},\"actualBoundingBoxLeft\":{actual_left},\
         \"actualBoundingBoxRight\":{actual_right},\
         \"actualBoundingBoxAscent\":{actual_ascent},\
         \"actualBoundingBoxDescent\":{actual_descent},\
         \"fontBoundingBoxAscent\":{ascent},\"fontBoundingBoxDescent\":{descent},\
         \"emHeightAscent\":{em_ascent},\"emHeightDescent\":{em_descent},\
         \"hangingBaseline\":{hanging},\"ideographicBaseline\":{ideographic},\
         \"alphabeticBaseline\":0,\"clusters\":[{clusters_json}],\
         \"inkDelta\":{ink_delta}}}",
        ink_delta = finite_metric(ink_delta),
    )
}

#[cfg(test)]
mod fused_put_tests {
    use super::*;

    fn plane(w: u32, h: u32, v: u8) -> Vec<u8> {
        vec![v; (w as usize) * (h as usize) * 4]
    }

    fn no_images(_: u32) -> Option<ResolvedImage> {
        None
    }

    #[test]
    fn consecutive_full_plane_puts_never_materialize() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[64,48]}]"#, &mut no_images);
        for i in 0..10u8 {
            reg.put_image_data(1, 0.0, 0.0, 64, 48, plane(64, 48, i));
        }
        let surf = reg.surfaces.get(&1).expect("surface");
        assert_eq!(
            surf.materialize_count, 0,
            "fused full-plane put path materialized a pending plane",
        );
        assert!(surf.verbatim_plane.is_some(), "plane should stay verbatim");
    }

    #[test]
    fn flush_between_puts_keeps_the_fused_path() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[32,32]}]"#, &mut no_images);
        for i in 0..5u8 {
            reg.put_image_data(1, 0.0, 0.0, 32, 32, plane(32, 32, i));
            let (_w, _h, out) = reg.flush(1).expect("flush");
            assert_eq!(out[0], i);
        }
        assert_eq!(reg.surfaces.get(&1).unwrap().materialize_count, 0);
    }

    #[test]
    fn a_drawing_op_after_a_put_materializes_once() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[32,32]}]"#, &mut no_images);
        reg.put_image_data(1, 0.0, 0.0, 32, 32, plane(32, 32, 7));
        let ops = r#"[{"o":"fillRect","a":[0,0,4,4]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert_eq!(reg.surfaces.get(&1).unwrap().materialize_count, 1);
    }

    #[test]
    fn a_flush_between_clear_and_redraw_keeps_the_previous_raster() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[40,20]}]"#, &mut no_images);
        reg.apply_ops(1, r#"[{"o":"fillRect","a":[0,0,40,20]}]"#, &mut no_images);
        let first = reg.flush(1).expect("frame 1 installs");
        assert!(
            first.2.iter().skip(3).step_by(4).any(|&a| a > 0),
            "frame 1 painted"
        );

        reg.apply_ops(1, r#"[{"o":"clearRect","a":[0,0,40,20]}]"#, &mut no_images);
        assert!(
            reg.flush(1).is_none(),
            "a reset-only scene must not overwrite the last good frame",
        );

        reg.apply_ops(1, r#"[{"o":"fillRect","a":[0,0,40,20]}]"#, &mut no_images);
        let second = reg.flush(1).expect("the completed frame installs");
        assert!(
            second.2.iter().skip(3).step_by(4).any(|&a| a > 0),
            "frame 2 painted"
        );
    }

    #[test]
    fn a_canvas_that_clears_and_draws_nothing_still_goes_blank() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[40,20]}]"#, &mut no_images);
        reg.apply_ops(1, r#"[{"o":"fillRect","a":[0,0,40,20]}]"#, &mut no_images);
        assert!(reg.flush(1).is_some());

        reg.apply_ops(1, r#"[{"o":"clearRect","a":[0,0,40,20]}]"#, &mut no_images);
        assert!(reg.flush(1).is_none(), "first flush holds the old frame");
        let blank = reg.flush(1).expect("second flush installs the clear");
        assert!(
            blank.2.iter().skip(3).step_by(4).all(|&a| a == 0),
            "the cleared plane is transparent",
        );
    }

    #[test]
    fn an_unchanged_surface_still_reports_clean() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[40,20]}]"#, &mut no_images);
        reg.apply_ops(1, r#"[{"o":"fillRect","a":[0,0,40,20]}]"#, &mut no_images);
        assert!(reg.flush(1).is_some());
        assert!(reg.flush(1).is_none());
        assert!(reg.flush(1).is_none());
    }
}

#[cfg(test)]
mod encode_png_tests {
    use super::*;

    fn no_images(_: u32) -> Option<ResolvedImage> {
        None
    }

    fn decode(png: &[u8]) -> Vec<u8> {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .expect("png info");
        let mut buf = vec![0u8; reader.output_buffer_size().expect("buf size")];
        reader.next_frame(&mut buf).expect("png frame");
        buf
    }

    #[test]
    fn encoding_leaves_no_memoized_raster_and_matches_flush() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,20]},{"o":"alpha","a":[0.5]},{"o":"fillRect","a":[0,0,30,20]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        let png = reg.encode_png(1);
        assert!(
            reg.surfaces[&1].raster_cache.is_none(),
            "encode memoized its raster"
        );
        let (_, _, flushed) = reg.flush(1).expect("flush");
        assert_eq!(decode(&png), *flushed);
        assert!(
            flushed[3] > 0 && flushed[3] < 255,
            "expected a partial-alpha pixel"
        );
    }

    #[test]
    fn unpremultiply_table_matches_rounded_division() {
        for a in 0..=255u8 {
            for c in 0..=255u8 {
                let want = if a == 0 || a == 255 {
                    c
                } else {
                    ((c as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8
                };
                let px = PremulRgba8 {
                    r: c,
                    g: c,
                    b: c,
                    a,
                };
                assert_eq!(unpremultiply(px), [want, want, want, a], "c={c} a={a}");
            }
        }
    }

    #[test]
    fn unpremultiply_into_matches_per_pixel_conversion() {
        let px = |c: u8, a: u8| PremulRgba8 {
            r: c,
            g: c / 2,
            b: c / 3,
            a,
        };
        let src = [
            px(10, 255),
            px(0, 0),
            px(200, 255),
            px(7, 0),
            px(10, 255),
            px(60, 128),
            px(0, 0),
            px(255, 255),
            px(1, 1),
            px(90, 200),
            px(30, 31),
        ];
        let mut out = vec![0u8; src.len() * 4];
        unpremultiply_into(&mut out, &src);
        let want: Vec<u8> = src.iter().flat_map(|p| unpremultiply(*p)).collect();
        assert_eq!(out, want);
    }

    #[test]
    fn get_image_data_crops_off_canvas_edges_like_the_flushed_plane() {
        let (w, h) = (13i64, 7i64);
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[13,7]},{"o":"fillStyle","g":{"k":"color","c":"rgb(200,100,50)"}},{"o":"alpha","a":[0.5]},{"o":"fillRect","a":[0,0,13,7]},{"o":"alpha","a":[1]},{"o":"fillRect","a":[4.5,1.5,8.5,3]},{"o":"clearRect","a":[0,5,3,2]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        let (_, _, plane) = reg.flush(1).expect("flush");
        assert!(
            plane
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 0 && p[3] < 255),
            "expected partial alpha"
        );
        for (sx, sy, sw, sh) in [(0, 0, 13, 7), (-3, -2, 18, 11), (5, 3, 4, 9), (-1, 6, 2, 1)] {
            let got = reg.get_image_data(1, sx, sy, sw, sh);
            let mut want = vec![0u8; (sw * sh * 4) as usize];
            for row in 0..sh as i64 {
                for col in 0..sw as i64 {
                    let (x, y) = (sx + col, sy + row);
                    if (0..w).contains(&x) && (0..h).contains(&y) {
                        let si = ((y * w + x) * 4) as usize;
                        let di = ((row * sw as i64 + col) * 4) as usize;
                        want[di..di + 4].copy_from_slice(&plane[si..si + 4]);
                    }
                }
            }
            assert_eq!(got, want, "crop {sx},{sy} {sw}x{sh}");
        }
        assert!(reg.get_image_data(1, 20, 0, 3, 3).iter().all(|&b| b == 0));
        assert!(reg.get_image_data(1, -5, 0, 3, 3).iter().all(|&b| b == 0));
    }

    #[test]
    fn a_verbatim_plane_encodes_without_rasterizing() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[8,4]}]"#, &mut no_images);
        let plane: Vec<u8> = (0..8 * 4 * 4).map(|i| i as u8).collect();
        reg.put_image_data(1, 0.0, 0.0, 8, 4, plane.clone());
        assert_eq!(decode(&reg.encode_png(1)), plane);
        let surf = &reg.surfaces[&1];
        assert!(surf.verbatim_plane.is_some() && surf.raster_cache.is_none());
    }
}

#[cfg(test)]
mod path2d_tests {
    use super::*;

    fn no_images(_: u32) -> Option<ResolvedImage> {
        None
    }

    fn alphas(reg: &mut CanvasRegistry, points: &[(usize, usize)]) -> Vec<u8> {
        let (w, _h, px) = reg.flush(1).expect("flush");
        points
            .iter()
            .map(|&(x, y)| px[(y * w as usize + x) * 4 + 3])
            .collect()
    }

    #[test]
    fn a_path2d_fill_leaves_the_default_path_alone() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[40,20]}]"#, &mut no_images);
        let ops = r#"[
            {"o":"beginPath"},{"o":"rect","a":[0,0,10,10]},
            {"o":"pathPush"},{"o":"svgPath","s":"M20 0h10v10h-10z"},{"o":"fill","s":"nonzero"},{"o":"pathPop"},
            {"o":"fill","s":"nonzero"}
        ]"#;
        reg.apply_ops(1, ops, &mut no_images);
        let a = alphas(&mut reg, &[(25, 5), (5, 5), (15, 5)]);
        assert!(a[0] > 0, "the Path2D was not filled");
        assert!(a[1] > 0, "the default path was lost");
        assert_eq!(a[2], 0, "filled outside both paths");
    }

    #[test]
    fn svg_path_data_follows_the_current_transform() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[40,20]}]"#, &mut no_images);
        let ops = r#"[
            {"o":"translate","a":[20,0]},
            {"o":"pathPush"},{"o":"svgPath","s":"M0 0 L10 0 L10 10 L0 10 Z"},{"o":"fill","s":"nonzero"},{"o":"pathPop"}
        ]"#;
        reg.apply_ops(1, ops, &mut no_images);
        let a = alphas(&mut reg, &[(25, 5), (5, 5)]);
        assert!(a[0] > 0);
        assert_eq!(a[1], 0);
    }
}

#[cfg(test)]
mod font_shorthand_tests {
    use super::measure_text;

    fn metrics(font: &str) -> serde_json::Value {
        serde_json::from_str(&measure_text("M", font)).expect("TextMetrics JSON")
    }

    #[test]
    fn measure_text_accepts_rem_without_changing_em() {
        let px = metrics("16px sans-serif");
        assert_eq!(metrics("1em sans-serif"), px);
        assert_eq!(metrics("1rem sans-serif"), px);
        assert!(px["width"].as_f64().is_some_and(|width| width > 0.0));
    }
}

#[cfg(test)]
mod spec_tests {
    use super::*;

    fn no_images(_: u32) -> Option<ResolvedImage> {
        None
    }

    fn flush(reg: &mut CanvasRegistry) -> (usize, Vec<u8>) {
        let (w, _, rgba) = reg.flush(1).expect("flush");
        (w as usize, rgba.as_ref().clone())
    }

    fn pixel(frame: &(usize, Vec<u8>), x: usize, y: usize) -> [u8; 4] {
        let i = (y * frame.0 + x) * 4;
        [frame.1[i], frame.1[i + 1], frame.1[i + 2], frame.1[i + 3]]
    }

    #[test]
    fn an_off_canvas_fill_casts_its_shadow() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#f00"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowBlur","a":[0]},
            {"o":"shadowOffsetX","a":[0]},
            {"o":"shadowOffsetY","a":[50]},
            {"o":"fillRect","a":[0,-50,100,50]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 50, 25), [0, 255, 0, 255]);
    }

    #[test]
    fn an_off_canvas_stroke_casts_its_shadow() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#f00"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowBlur","a":[0]},
            {"o":"shadowOffsetY","a":[50]},
            {"o":"strokeStyle","g":{"k":"color","c":"#f00"}},
            {"o":"lineWidth","a":[50]},
            {"o":"strokeRect","a":[0,-75,100,50]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 50, 25), [0, 255, 0, 255]);
    }

    #[test]
    fn shadow_blur_above_f32_max_does_not_hang_or_panic() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowBlur","a":[1e39]},
            {"o":"fillRect","a":[10,10,10,10]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(
            pixel(&frame, 15, 15),
            [0, 0, 0, 255],
            "the shape still renders under an overflowing shadowBlur",
        );
    }

    #[test]
    fn shadow_offset_above_f32_max_does_not_panic() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#00f"}},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowOffsetX","a":[1e39]},
            {"o":"shadowOffsetY","a":[-1e39]},
            {"o":"fillRect","a":[10,10,10,10]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(
            pixel(&frame, 15, 15),
            [0, 0, 255, 255],
            "an off-canvas shadow leaves the shape untouched",
        );
    }

    #[test]
    fn shadow_offset_beyond_the_layer_budget_keeps_the_shape() {
        let mut reg = CanvasRegistry::default();
        // Both offsets sit at MAX_SHADOW_OFFSET, where the expanded layer would
        // be ~68 million pixels; the shadow is dropped, not the shape.
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#00f"}},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowOffsetX","a":[8192]},
            {"o":"shadowOffsetY","a":[8192]},
            {"o":"fillRect","a":[10,10,20,20]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let surf = reg.surfaces.get(&1).expect("surface");
        assert_eq!(surf.shadow_layers, 0, "the oversized layer is never pushed");
        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 15, 15), [0, 0, 255, 255]);
    }

    #[test]
    fn the_shadow_layer_budget_caps_layers_per_flush() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(
            1,
            r##"[{"o":"resize","a":[8,8]},
                {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
                {"o":"shadowOffsetX","a":[1]}]"##,
            &mut no_images,
        );
        for _ in 0..(MAX_SHADOW_LAYERS_PER_FLUSH + 8) {
            reg.apply_ops(1, r#"[{"o":"fillRect","a":[0,0,2,2]}]"#, &mut no_images);
        }
        assert_eq!(
            reg.surfaces.get(&1).expect("surface").shadow_layers,
            MAX_SHADOW_LAYERS_PER_FLUSH,
            "the per-flush budget stops the layer count",
        );
        let _ = flush(&mut reg);
        assert_eq!(
            reg.surfaces.get(&1).expect("surface").shadow_layers,
            0,
            "a flush releases the layers and restarts the budget",
        );
    }

    #[test]
    fn shadow_with_active_clip_preserves_shape_and_shadow() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"beginPath"},
            {"o":"rect","a":[0,0,50,50]},
            {"o":"clip"},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowBlur","a":[0]},
            {"o":"shadowOffsetY","a":[15]},
            {"o":"fillStyle","g":{"k":"color","c":"#00f"}},
            {"o":"fillRect","a":[10,10,10,10]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 15, 15), [0, 0, 255, 255], "blue shape");
        assert_eq!(pixel(&frame, 15, 30), [0, 255, 0, 255], "green shadow");
        assert_eq!(pixel(&frame, 60, 20), [0, 0, 0, 0], "outside the clip");
    }

    #[test]
    fn clear_rect_casts_no_shadow() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#f00"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"shadowColor","g":{"k":"color","c":"#0f0"}},
            {"o":"shadowBlur","a":[0]},
            {"o":"shadowOffsetY","a":[50]},
            {"o":"clearRect","a":[0,-50,100,50]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 50, 25), [255, 0, 0, 255]);
    }

    #[test]
    fn a_context_less_canvas_covers_a_destructive_composite() {
        for composite in [
            "copy",
            "destination-atop",
            "destination-in",
            "source-in",
            "source-out",
        ] {
            let mut reg = CanvasRegistry::default();
            let ops = format!(
                r#"[
                    {{"o":"resize","a":[100,50]}},
                    {{"o":"fillStyle","g":{{"k":"color","c":"rgba(0, 255, 255, 0.5)"}}}},
                    {{"o":"fillRect","a":[0,0,100,50]}},
                    {{"o":"composite","s":"{composite}"}},
                    {{"o":"drawImage","s":"canvas","id":2,"sw":100,"sh":50,"a":[0,0]}}
                ]"#
            );
            reg.apply_ops(1, &ops, &mut no_images);
            let frame = flush(&mut reg);
            assert_eq!(pixel(&frame, 50, 25), [0, 0, 0, 0], "{composite}");
        }
    }

    #[test]
    fn a_zero_sized_canvas_source_draws_nothing() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#0f0"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"composite","s":"copy"},
            {"o":"drawImage","s":"canvas","id":2,"sw":0,"sh":50,"a":[0,0]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 50, 25), [0, 255, 0, 255]);
    }

    #[test]
    fn a_context_less_canvas_draw_image_shares_a_one_pixel_backing() {
        let mut reg = CanvasRegistry::default();
        let paint = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#0f0"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"drawImage","s":"canvas","id":2,"sw":4096,"sh":4096,
             "a":[0,0,4096,4096,0,0,100,50]}
        ]"##;
        reg.apply_ops(1, paint, &mut no_images);
        let frame = flush(&mut reg);
        assert_eq!(
            pixel(&frame, 50, 25),
            [0, 255, 0, 255],
            "a transparent source-over draw leaves the destination alone",
        );

        let destructive = r##"[
            {"o":"composite","s":"copy"},
            {"o":"drawImage","s":"canvas","id":2,"sw":4096,"sh":4096,
             "a":[0,0,4096,4096,0,0,100,50]},
            {"o":"drawImage","s":"canvas","id":2,"sw":4096,"sh":4096,
             "a":[0,0,4096,4096,0,0,100,50]}
        ]"##;
        reg.apply_ops(1, destructive, &mut no_images);

        let backing = reg.transparent.clone().expect("context-less backing");
        assert_eq!(
            (backing.width(), backing.height()),
            (1, 1),
            "two 4096x4096 context-less draws must share a 1x1 backing",
        );
        assert_eq!(
            backing.data_as_u8_slice().len(),
            4,
            "the shared backing is four bytes, not 64 MiB",
        );
        assert!(
            Arc::ptr_eq(&backing, &reg.transparent_pixmap()),
            "both draws reused the shared transparent backing",
        );

        let frame = flush(&mut reg);
        assert_eq!(pixel(&frame, 50, 25), [0, 0, 0, 0], "copy cleared the rect");
    }

    #[test]
    fn gradient_stops_are_sorted_before_peniko() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,10]},
            {"o":"fillStyle","g":{"k":"linear","v":[0,0,100,0],
                "stops":[[1,"#0000ff"],[0,"#ff0000"]]}},
            {"o":"fillRect","a":[0,0,100,10]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        let left = pixel(&frame, 2, 5);
        let right = pixel(&frame, 97, 5);
        assert!(left[0] > 200 && left[2] < 60, "left stop is red: {left:?}");
        assert!(
            right[2] > 200 && right[0] < 60,
            "right stop is blue: {right:?}"
        );
    }

    #[test]
    fn gradient_stops_accept_modern_colors() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,10]},
            {"o":"fillStyle","g":{"k":"linear","v":[0,0,100,0],
                "stops":[[0,"#ff0000"],[1,"color(srgb 0 0.5 0.5)"]]}},
            {"o":"fillRect","a":[0,0,100,10]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        let left = pixel(&frame, 2, 5);
        let right = pixel(&frame, 97, 5);
        assert!(left[0] > 200 && left[1] < 60, "left stop is red: {left:?}");
        assert!(
            right[0] < 60 && right[1] > 90 && right[2] > 90,
            "right stop is teal: {right:?}"
        );
    }

    #[test]
    fn gradient_stops_accept_color_mix() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"linear","v":[0,0,100,0],
                "stops":[[0,"#f00"],[1,"color-mix(in srgb, #0f0, #00f)"]]}},
            {"o":"fillRect","a":[0,0,100,50]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        let near = |actual: [u8; 4], expected: [u8; 3]| {
            actual[3] == 255
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(a, e)| (*a as i16 - e as i16).abs() <= 3)
        };
        assert!(
            near(pixel(&frame, 25, 25), [212, 81, 61]),
            "quarter stop is the color-mix result: {:?}",
            pixel(&frame, 25, 25)
        );
        assert!(
            near(pixel(&frame, 50, 25), [167, 106, 88]),
            "halfway between red and the color-mix result: {:?}",
            pixel(&frame, 50, 25)
        );
        assert!(
            near(pixel(&frame, 75, 25), [113, 120, 109]),
            "three quarters toward the color-mix result: {:?}",
            pixel(&frame, 75, 25)
        );
    }

    #[test]
    fn gradient_stops_accept_relative_color() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"linear","v":[0,0,100,0],
                "stops":[[0,"#f00"],[1,"color(srgb 0 1 0)"]]}},
            {"o":"fillRect","a":[0,0,100,50]}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        let near = |actual: [u8; 4], expected: [u8; 3]| {
            actual[3] == 255
                && actual
                    .iter()
                    .zip(expected)
                    .all(|(a, e)| (*a as i16 - e as i16).abs() <= 3)
        };
        assert!(
            near(pixel(&frame, 25, 25), [236, 116, 0]),
            "quarter stop is the relative color result: {:?}",
            pixel(&frame, 25, 25)
        );
        assert!(
            near(pixel(&frame, 50, 25), [208, 170, 0]),
            "halfway between red and the relative color result: {:?}",
            pixel(&frame, 50, 25)
        );
        assert!(
            near(pixel(&frame, 75, 25), [159, 214, 0]),
            "three quarters toward the relative color result: {:?}",
            pixel(&frame, 75, 25)
        );
    }

    #[test]
    fn space_separated_rgb_serializes_as_legacy_srgb() {
        // CSS treats the space-separated rgb() syntax as a legacy sRGB color,
        // so a gradient built from it must keep sRGB interpolation.
        assert_eq!(
            serialize_css_color("rgb(0 128 128)").as_deref(),
            Some("#008080")
        );
    }

    #[test]
    fn legacy_hsl_requires_percentage_saturation_and_lightness() {
        assert_eq!(serialize_css_color("hsl(0, 0, 50%)"), None);
        assert_eq!(serialize_css_color("hsl(0, 100%, 0)"), None);
        assert_eq!(serialize_css_color("hsla(0, 0, 50%, 1)"), None);
        assert_eq!(
            serialize_css_color("hsl(0, 0%, 50%)").as_deref(),
            Some("#808080")
        );
        assert_eq!(
            serialize_css_color("hsl( -240 , 100% , 50% )").as_deref(),
            Some("#00ff00")
        );
        assert_eq!(
            serialize_css_color("hsla( 120.0 , 100.0% , 50.0% , 1 )").as_deref(),
            Some("#00ff00")
        );
    }

    #[test]
    fn modern_colors_serialize_with_their_color_space() {
        assert_eq!(
            serialize_css_color("color-mix(in srgb, red, blue)").as_deref(),
            Some("color(srgb 0.5 0 0.5)")
        );
        assert_eq!(
            serialize_css_color("color-mix(in srgb, red, color(srgb 1 0 0))").as_deref(),
            Some("color(srgb 1 0 0)")
        );
        assert_eq!(
            serialize_css_color("rgb(from red g r b)").as_deref(),
            Some("color(srgb 0 1 0)")
        );
        assert_eq!(
            serialize_css_color("color(from color(srgb 0.25 0.5 0.75 / 0.5) srgb r g b / alpha)")
                .as_deref(),
            Some("color(srgb 0.25 0.5 0.75 / 0.5)")
        );
        // `currentcolor` is substituted with the canvas element's computed
        // colour before this point; these are the resulting expressions.
        assert_eq!(
            serialize_css_color("color-mix(in srgb, black, #ff00ff)").as_deref(),
            Some("color(srgb 0.5 0 0.5)")
        );
        assert_eq!(
            serialize_css_color("rgb(from #ff00ff g r b)").as_deref(),
            Some("color(srgb 0 1 1)")
        );
        // Relative hsl() is not legacy syntax even though hsl() is, so it must
        // not be folded through the hex path.
        assert_eq!(
            serialize_css_color("hsl(from red h s l)").as_deref(),
            Some("color(srgb 1 0 0)")
        );
    }

    #[test]
    fn legacy_colors_keep_hex_and_rgba_serialization() {
        // Negative controls: modern support must not move legacy values.
        assert_eq!(serialize_css_color("red").as_deref(), Some("#ff0000"));
        assert_eq!(
            serialize_css_color("rgba(0, 255, 255, 0.5)").as_deref(),
            Some("rgba(0, 255, 255, 0.5)")
        );
        assert_eq!(
            serialize_css_color("hsl(120 100% 50%)").as_deref(),
            Some("#00ff00")
        );
        // `rgb()` with missing channels is modern syntax but still serializes
        // through the legacy hex path after resolution.
        assert_eq!(
            serialize_css_color("rgb(none none none)").as_deref(),
            Some("#000000")
        );
    }

    #[test]
    fn system_colors_resolve_to_an_opaque_value() {
        let shadow = serialize_css_color("ThreeDDarkShadow").expect("system color");
        assert!(shadow.starts_with('#') && shadow.len() == 7, "{shadow}");
        assert_ne!(shadow, "#ff0000");
        assert_eq!(
            serialize_css_color("CanvasText").as_deref(),
            Some("#000000")
        );
        assert_eq!(serialize_css_color("canvas").as_deref(), Some("#ffffff"));
    }

    #[test]
    fn negative_round_rect_radii_follow_their_edges() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#f00"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#0f0"}},
            {"o":"beginPath"},
            {"o":"roundRect","a":[0,0,50,25,10,10,0,0,0,0,0,0]},
            {"o":"roundRect","a":[100,0,-50,25,10,10,0,0,0,0,0,0]},
            {"o":"roundRect","a":[0,50,50,-25,10,10,0,0,0,0,0,0]},
            {"o":"roundRect","a":[100,50,-50,-25,10,10,0,0,0,0,0,0]},
            {"o":"fill","s":"nonzero"}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        for (x, y) in [(25, 12), (75, 12), (25, 37), (75, 37)] {
            assert_eq!(pixel(&frame, x, y), [0, 255, 0, 255], "centre {x},{y}");
        }
        for (x, y) in [(1, 1), (98, 1), (1, 48), (98, 48)] {
            assert_eq!(pixel(&frame, x, y), [255, 0, 0, 255], "corner {x},{y}");
        }
    }

    #[test]
    fn a_single_negative_extent_reverses_round_rect_winding() {
        let mut reg = CanvasRegistry::default();
        let ops = r##"[
            {"o":"resize","a":[100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#0f0"}},
            {"o":"fillRect","a":[0,0,100,50]},
            {"o":"fillStyle","g":{"k":"color","c":"#f00"}},
            {"o":"beginPath"},
            {"o":"roundRect","a":[0,0,50,50,0,0,0,0,0,0,0,0]},
            {"o":"roundRect","a":[100,50,-50,-50,0,0,0,0,0,0,0,0]},
            {"o":"roundRect","a":[0,25,100,-25,0,0,0,0,0,0,0,0]},
            {"o":"roundRect","a":[100,25,-100,25,0,0,0,0,0,0,0,0]},
            {"o":"fill","s":"nonzero"}
        ]"##;
        reg.apply_ops(1, ops, &mut no_images);
        let frame = flush(&mut reg);
        for (x, y) in [(25, 12), (75, 12), (25, 37), (75, 37)] {
            assert_eq!(pixel(&frame, x, y), [0, 255, 0, 255], "cancelled {x},{y}");
        }
    }

    #[test]
    fn is_point_in_path_includes_the_path_edge() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},{"o":"rect","a":[0,0,20,20]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        for (x, y) in [
            (0.0, 0.0),
            (10.0, 0.0),
            (20.0, 0.0),
            (20.0, 10.0),
            (20.0, 20.0),
            (0.0, 20.0),
            (0.0, 10.0),
        ] {
            assert!(
                reg.is_point_in_path(1, x, y, false),
                "{x},{y} is on the path"
            );
        }
        for (x, y) in [(10.0, -0.01), (10.0, 20.01), (-0.01, 10.0), (20.01, 10.0)] {
            assert!(!reg.is_point_in_path(1, x, y, false), "{x},{y} is outside");
        }
        assert!(reg.is_point_in_path(1, 10.0, 10.0, false));
    }

    #[test]
    fn is_point_in_path_rejects_a_singular_transform() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[
            {"o":"resize","a":[40,40]},
            {"o":"scale","a":[0,0]},
            {"o":"rect","a":[-10,-10,20,20]}
        ]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(!reg.is_point_in_path(1, 0.0, 0.0, false));
        assert!(!reg.is_point_in_path(1, 0.0, 0.0, true));
    }

    #[test]
    fn is_point_in_path_ignores_a_later_singular_transform() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[
            {"o":"resize","a":[40,40]},
            {"o":"rect","a":[0,0,10,10]},
            {"o":"scale","a":[0,0]}
        ]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(
            reg.is_point_in_path(1, 5.0, 5.0, false),
            "a later scale(0, 0) must not invalidate the built path",
        );
    }

    #[test]
    fn is_point_in_path_rejects_path_built_under_singular_transform() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[
            {"o":"resize","a":[40,40]},
            {"o":"scale","a":[0,0]},
            {"o":"rect","a":[-10,-10,20,20]},
            {"o":"resetTransform"}
        ]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(
            !reg.is_point_in_path(1, 0.0, 0.0, false),
            "a path collapsed to one point encloses nothing",
        );
    }

    #[test]
    fn is_point_in_path_survives_an_extreme_scale() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[
            {"o":"resize","a":[40,40]},
            {"o":"scale","a":[1.7976931348623157e308,1.7976931348623157e308]},
            {"o":"rect","a":[-10,-10,20,20]}
        ]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(reg.is_point_in_path(1, 0.0, 0.0, false));
        assert!(reg.is_point_in_path(1, 0.0, 0.0, true));
    }

    #[test]
    fn shadow_offset_u16_overflow_range_keeps_the_shape() {
        for offset in [32750.0_f64, 40000.0, 70000.0, 100000.0] {
            let mut reg = CanvasRegistry::default();
            let ops = format!(
                r##"[
                    {{"o":"resize","a":[100,50]}},
                    {{"o":"shadowColor","g":{{"k":"color","c":"#0f0"}}}},
                    {{"o":"shadowOffsetX","a":[{offset}]}},
                    {{"o":"fillStyle","g":{{"k":"color","c":"#00f"}}}},
                    {{"o":"fillRect","a":[10,10,20,20]}}
                ]"##
            );
            reg.apply_ops(1, &ops, &mut no_images);
            let frame = flush(&mut reg);
            assert_eq!(
                pixel(&frame, 15, 15),
                [0, 0, 255, 255],
                "offset {offset} must neither panic nor drop the shape",
            );
        }
    }
}

#[cfg(test)]
mod hit_and_spacing_tests {
    use super::*;

    fn no_images(_: u32) -> Option<ResolvedImage> {
        None
    }

    fn metrics(letter: Option<&str>, word: Option<&str>, align: Option<&str>) -> serde_json::Value {
        serde_json::from_str(&measure_text_styled(
            "Hello World",
            "20px sans-serif",
            letter.map(str::to_string),
            word.map(str::to_string),
            align.map(str::to_string),
            None,
            None,
        ))
        .expect("TextMetrics JSON")
    }

    #[test]
    fn is_point_in_path_closes_an_open_subpath() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},
            {"o":"beginPath"},{"o":"moveTo","a":[0,0]},
            {"o":"lineTo","a":[20,0]},{"o":"lineTo","a":[20,20]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(reg.is_point_in_path(1, 15.0, 5.0, false), "interior");
        assert!(reg.is_point_in_path(1, 10.0, 10.0, false), "closing edge");
        assert!(!reg.is_point_in_path(1, 5.0, 15.0, false), "outside");
    }

    #[test]
    fn is_point_in_stroke_hits_the_expanded_band() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},{"o":"lineWidth","a":[4]},
            {"o":"beginPath"},{"o":"moveTo","a":[0,10]},{"o":"lineTo","a":[40,10]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(reg.is_point_in_stroke(1, 20.0, 10.0));
        assert!(reg.is_point_in_stroke(1, 20.0, 11.9));
        assert!(!reg.is_point_in_stroke(1, 20.0, 12.5));
        assert!(!reg.is_point_in_stroke(1, 20.0, 5.0));
    }

    #[test]
    fn is_point_in_stroke_expands_the_pen_in_user_space() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},{"o":"scale","a":[2,2]},
            {"o":"lineWidth","a":[4]},{"o":"beginPath"},
            {"o":"moveTo","a":[0,10]},{"o":"lineTo","a":[20,10]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        // The line runs from (0, 20) to (40, 20) in device space, so a 4px
        // user-space pen is 8px wide there.
        assert!(reg.is_point_in_stroke(1, 20.0, 23.5));
        assert!(!reg.is_point_in_stroke(1, 20.0, 25.0));
    }

    #[test]
    fn is_point_in_stroke_hits_a_dash_at_high_scale() {
        // WPT 2d.path.isPointInStroke.scaleddashes: the dash pattern and the
        // ellipse are in user space, and the transform scales both by 20.
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[100,50]},
            {"o":"lineDash","a":[10,21.4159]},
            {"o":"scale","a":[20,20]},
            {"o":"ellipse","a":[6,10,5,5,0,0,6.283185307179586,0]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(reg.is_point_in_stroke(1, 11.0 * 20.0, 10.0 * 20.0), "t=0");
        assert!(reg.is_point_in_stroke(1, 8.70 * 20.0, 14.21 * 20.0), "t=5");
        assert!(
            reg.is_point_in_stroke(1, 4.10 * 20.0, 14.63 * 20.0),
            "t=9.8"
        );
        assert!(
            !reg.is_point_in_stroke(1, 3.74 * 20.0, 14.46 * 20.0),
            "t=10.2 is past the dash"
        );
    }

    #[test]
    fn is_point_in_stroke_ignores_a_degenerate_dash_period() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},{"o":"lineWidth","a":[4]},
            {"o":"lineDash","a":[0,0]},
            {"o":"beginPath"},{"o":"moveTo","a":[0,10]},{"o":"lineTo","a":[40,10]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        // A zero-period dash would make the expander emit an unbounded number
        // of dashes; the hit test falls back to the solid pen instead.
        assert!(reg.is_point_in_stroke(1, 20.0, 10.0));
        assert!(!reg.is_point_in_stroke(1, 20.0, 12.5));
    }

    #[test]
    fn is_point_in_stroke_bounds_the_dash_count_of_a_huge_path() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},{"o":"lineDash","a":[0.001,0.001]},
            {"o":"beginPath"},{"o":"moveTo","a":[0,0]},{"o":"lineTo","a":[1000000000,0]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        // A 1e9-unit path at a 0.002 period is 5e11 dashes; the hit test must
        // fall back to the solid pen instead of expanding them.
        assert!(!reg.is_point_in_stroke(1, 500.0, 10.0), "off the pen");
        assert!(reg.is_point_in_stroke(1, 500.0, 0.0), "on the solid pen");
    }

    #[test]
    fn is_point_in_stroke_rejects_a_singular_transform() {
        let mut reg = CanvasRegistry::default();
        let ops = r#"[{"o":"resize","a":[40,40]},{"o":"scale","a":[0,0]},
            {"o":"beginPath"},{"o":"moveTo","a":[0,0]},{"o":"lineTo","a":[10,10]}]"#;
        reg.apply_ops(1, ops, &mut no_images);
        assert!(!reg.is_point_in_stroke(1, 0.0, 0.0));
    }

    #[test]
    fn is_point_in_stroke_rejects_an_empty_path() {
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(1, r#"[{"o":"resize","a":[40,40]}]"#, &mut no_images);
        assert!(!reg.is_point_in_stroke(1, 10.0, 10.0));
    }

    #[test]
    fn measure_text_adds_letter_and_word_spacing() {
        let base = metrics(None, None, None);
        let spaced = metrics(Some("2px"), Some("5px"), None);
        let delta =
            spaced["width"].as_f64().expect("width") - base["width"].as_f64().expect("width");
        // "Hello World" has 11 characters and one ASCII space.
        assert!((delta - (2.0 * 11.0 + 5.0)).abs() < 0.01, "delta {delta}");
    }

    #[test]
    fn letter_spacing_extends_the_ink_box_by_one_less_step() {
        let measure = |letter: Option<&str>| -> serde_json::Value {
            serde_json::from_str(&measure_text_styled(
                "Hello",
                "20px sans-serif",
                letter.map(str::to_string),
                None,
                None,
                None,
                None,
            ))
            .expect("TextMetrics JSON")
        };
        let base = measure(None);
        let spaced = measure(Some("10px"));
        let width_delta =
            spaced["width"].as_f64().expect("width") - base["width"].as_f64().expect("width");
        let right_delta = spaced["actualBoundingBoxRight"].as_f64().expect("right")
            - base["actualBoundingBoxRight"].as_f64().expect("right");
        // "Hello" has 5 characters: 5 spacing steps for the advance, 4 for ink.
        assert!(
            (width_delta - 50.0).abs() < 0.01,
            "width delta {width_delta}"
        );
        assert!(
            (right_delta - 40.0).abs() < 0.01,
            "right delta {right_delta}"
        );
    }

    #[test]
    fn spacing_lengths_follow_css_absolute_units() {
        assert_eq!(parse_css_spacing("1in", 10.0), 96.0);
        assert_eq!(parse_css_spacing("1pc", 10.0), 16.0);
        assert_eq!(parse_css_spacing("1em", 20.0), 20.0);
        assert_eq!(parse_css_spacing("-0.5em", 20.0), -10.0);
        assert_eq!(parse_css_spacing("0", 20.0), 0.0);
    }

    fn measure_with(text: &str, font: &str, kerning: Option<&str>) -> serde_json::Value {
        serde_json::from_str(&measure_text_styled(
            text,
            font,
            None,
            None,
            None,
            None,
            kerning.map(str::to_string),
        ))
        .expect("TextMetrics JSON")
    }

    #[test]
    fn small_caps_changes_the_advance() {
        let normal = measure_with("Hello World", "32px serif", None);
        let caps = measure_with("Hello World", "small-caps 32px serif", None);
        assert_ne!(
            normal["width"], caps["width"],
            "smcp must change the advance of lowercase text"
        );
        // Uppercase text has no small-cap substitution to make.
        assert_eq!(
            measure_with("HELLO", "32px serif", None)["width"],
            measure_with("HELLO", "small-caps 32px serif", None)["width"],
        );
    }

    #[test]
    fn kerning_none_widens_the_advance() {
        let normal = measure_with("TAWATAVA", "20px sans-serif", Some("normal"));
        let auto = measure_with("TAWATAVA", "20px sans-serif", Some("auto"));
        let none = measure_with("TAWATAVA", "20px sans-serif", Some("none"));
        assert_eq!(
            normal["width"], auto["width"],
            "auto uses the font's default kerning"
        );
        assert!(
            normal["width"].as_f64() < none["width"].as_f64(),
            "disabling kern must widen the advance: {} vs {}",
            normal["width"],
            none["width"]
        );
    }

    #[test]
    fn leading_whitespace_shifts_the_ink_box_instead_of_inking_it() {
        let bare = measure_with("A", "50px serif", None);
        let lead = measure_with(" A", "50px serif", None);
        let trail = measure_with("A ", "50px serif", None);
        let lead_left = lead["actualBoundingBoxLeft"].as_f64().expect("left");
        let bare_left = bare["actualBoundingBoxLeft"].as_f64().expect("left");
        assert!(
            lead_left <= -1.0,
            "the leading space moves the ink left of the origin: {lead_left}"
        );
        assert!(
            bare_left.abs() < 1.0,
            "text without leading whitespace stays at the origin"
        );
        assert_eq!(
            bare["actualBoundingBoxRight"], trail["actualBoundingBoxRight"],
            "trailing whitespace adds no ink"
        );
    }

    #[test]
    fn measure_text_align_moves_the_ink_box_across_the_advance() {
        let left = metrics(None, None, Some("left"));
        let right = metrics(None, None, Some("right"));
        let center = metrics(None, None, Some("center"));
        let width = left["width"].as_f64().expect("width");
        let left_left = left["actualBoundingBoxLeft"].as_f64().expect("left");
        let left_right = left["actualBoundingBoxRight"].as_f64().expect("right");
        let right_left = right["actualBoundingBoxLeft"].as_f64().expect("left");
        let right_right = right["actualBoundingBoxRight"].as_f64().expect("right");
        let center_left = center["actualBoundingBoxLeft"].as_f64().expect("left");
        let center_right = center["actualBoundingBoxRight"].as_f64().expect("right");
        assert!(left_left < left_right);
        assert!(right_left > right_right);
        assert!((right_left - (left_left + width)).abs() < 0.01);
        assert!((right_right - (left_right - width)).abs() < 0.01);
        assert!((center_left - (left_left + width / 2.0)).abs() < 0.01);
        assert!((center_right - (left_right - width / 2.0)).abs() < 0.01);
    }

    fn text_width(text: &str) -> f64 {
        let m: serde_json::Value =
            serde_json::from_str(&measure_text(text, "20px sans-serif")).expect("TextMetrics JSON");
        m["width"].as_f64().expect("width")
    }

    #[test]
    fn whitespace_controls_become_spaces_and_null_is_dropped() {
        // Tab, line feed, form feed and carriage return are U+0020.
        let space = text_width("A B");
        assert_eq!(text_width("A\tB"), space, "tab");
        assert_eq!(text_width("A\nB"), space, "line feed");
        assert_eq!(text_width("A\u{000C}B"), space, "form feed");
        assert_eq!(text_width("A\rB"), space, "carriage return");
        // Runs are not collapsed, and U+0000 takes no space.
        assert_eq!(text_width("A\t\tB"), text_width("A  B"), "run");
        assert_eq!(text_width("A\u{0000}B"), text_width("AB"), "null");
    }

    #[test]
    fn em_heights_split_the_font_size() {
        for size in [10.0, 20.0, 50.0] {
            let m: serde_json::Value =
                serde_json::from_str(&measure_text("A", &format!("{size}px sans-serif")))
                    .expect("TextMetrics JSON");
            let ascent = m["emHeightAscent"].as_f64().expect("emHeightAscent");
            let descent = m["emHeightDescent"].as_f64().expect("emHeightDescent");
            assert!(
                (ascent + descent - size).abs() < 0.01,
                "em box is {ascent} + {descent}, not {size}"
            );
        }
    }
}

#[cfg(test)]
mod text_cluster_tests {
    use super::*;

    fn no_images(_: u32) -> Option<ResolvedImage> {
        None
    }

    fn metrics(text: &str, font: &str) -> serde_json::Value {
        serde_json::from_str(&measure_text_styled(
            text, font, None, None, None, None, None,
        ))
        .expect("TextMetrics JSON")
    }

    fn clusters(m: &serde_json::Value) -> &Vec<serde_json::Value> {
        m["clusters"].as_array().expect("clusters")
    }

    fn f(m: &serde_json::Value, key: &str) -> f32 {
        m[key].as_f64().expect(key) as f32
    }

    /// The leftmost and rightmost columns with any painted alpha.
    fn ink_columns(reg: &mut CanvasRegistry) -> Option<(usize, usize)> {
        let (w, h, rgba) = reg.flush(1).expect("flush");
        let w = w as usize;
        let mut min = usize::MAX;
        let mut max = 0usize;
        for y in 0..h as usize {
            for x in 0..w {
                if rgba[(y * w + x) * 4 + 3] > 8 {
                    min = min.min(x);
                    max = max.max(x);
                }
            }
        }
        (min != usize::MAX).then_some((min, max))
    }

    #[test]
    fn clusters_cover_the_text_in_logical_order() {
        let m = metrics("ABC", "40px sans-serif");
        let list = clusters(&m);
        assert_eq!(list.len(), 3, "one cluster per Latin glyph");
        for (i, cluster) in list.iter().enumerate() {
            assert_eq!(cluster["start"].as_u64(), Some(i as u64));
            assert_eq!(cluster["end"].as_u64(), Some(i as u64 + 1));
        }
        assert!(f(&list[0], "x").abs() < 0.01, "first cluster starts at 0");
        let total: f32 = list.iter().map(|c| f(c, "width")).sum();
        assert!(
            (total - f(&m, "width")).abs() < 0.01,
            "cluster advances {total} do not sum to the text width {}",
            f(&m, "width"),
        );
        assert!(
            (f(&list[1], "x") - f(&list[0], "width")).abs() < 0.01,
            "the second cluster starts at the first advance",
        );
    }

    #[test]
    fn cluster_ink_union_reproduces_the_full_text_box() {
        for (text, font, align) in [
            ("ABC", "40px sans-serif", None),
            ("Hello", "24px serif", Some("left")),
            ("Hello", "24px serif", Some("center")),
            ("Hello", "24px serif", Some("right")),
        ] {
            let m: serde_json::Value = serde_json::from_str(&measure_text_styled(
                text,
                font,
                None,
                None,
                align.map(str::to_string),
                None,
                None,
            ))
            .expect("TextMetrics JSON");
            let width = f(&m, "width");
            let shift = match align {
                Some("right") => -width,
                Some("center") => -width / 2.0,
                _ => 0.0,
            };
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut ascent: f32 = 0.0;
            let mut descent: f32 = 0.0;
            for cluster in clusters(&m) {
                if cluster["ink"].as_bool() != Some(true) {
                    continue;
                }
                min_x = min_x.min(f(cluster, "inkLeft"));
                max_x = max_x.max(f(cluster, "inkRight"));
                ascent = ascent.max(f(cluster, "inkAscent"));
                descent = descent.max(f(cluster, "inkDescent"));
            }
            let left = -min_x - shift;
            let right = max_x + f(&m, "inkDelta") + shift;
            assert!(
                (left - f(&m, "actualBoundingBoxLeft")).abs() < 0.01,
                "{text}/{align:?}: left {left} != {}",
                f(&m, "actualBoundingBoxLeft"),
            );
            assert!(
                (right - f(&m, "actualBoundingBoxRight")).abs() < 0.01,
                "{text}/{align:?}: right {right} != {}",
                f(&m, "actualBoundingBoxRight"),
            );
            assert!((ascent - f(&m, "actualBoundingBoxAscent")).abs() < 0.01);
            assert!((descent - f(&m, "actualBoundingBoxDescent")).abs() < 0.01);
        }
    }

    #[test]
    fn cluster_ink_matches_the_rendered_text() {
        let m = metrics("AB", "40px sans-serif");
        let list = clusters(&m);
        assert_eq!(list.len(), 2);
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(
            1,
            r##"[
                {"o":"resize","a":[200,100]},
                {"o":"fillStyle","g":{"k":"color","c":"#000"}},
                {"o":"font","s":"40px sans-serif"},
                {"o":"textBaseline","s":"top"},
                {"o":"fillText","s":"AB","a":[10,10]}
            ]"##,
            &mut no_images,
        );
        let (min_x, max_x) = ink_columns(&mut reg).expect("text painted");
        let expected_left = 10.0 - f(&m, "actualBoundingBoxLeft");
        let expected_right = 10.0 + f(&m, "actualBoundingBoxRight");
        assert!(
            (min_x as f32 - expected_left).abs() <= 1.5,
            "painted left {min_x} != {expected_left}",
        );
        assert!(
            (max_x as f32 - expected_right).abs() <= 1.5,
            "painted right {max_x} != {expected_right}",
        );

        // Drawing the second cluster alone at its reported pen position must
        // land where the full run puts it.
        let mut reg = CanvasRegistry::default();
        reg.apply_ops(
            1,
            &format!(
                r##"[{{"o":"resize","a":[200,100]}},
                    {{"o":"fillStyle","g":{{"k":"color","c":"#000"}}}},
                    {{"o":"font","s":"40px sans-serif"}},
                    {{"o":"textBaseline","s":"top"}},
                    {{"o":"fillText","s":"B","a":[{},10]}}]"##,
                10.0 + f(&list[1], "x"),
            ),
            &mut no_images,
        );
        let (alone_min, _) = ink_columns(&mut reg).expect("text painted");
        let cluster_left = 10.0 + f(&list[1], "inkLeft");
        assert!(
            (alone_min as f32 - cluster_left).abs() <= 1.5,
            "standalone cluster left {alone_min} != {cluster_left}",
        );
    }

    #[test]
    fn emoji_with_a_variation_selector_is_one_utf16_cluster() {
        let m = metrics("\u{263A}\u{FE0F}", "40px serif");
        let list = clusters(&m);
        assert_eq!(list.len(), 1, "base and VS16 share a grapheme cluster");
        assert_eq!(list[0]["start"].as_u64(), Some(0));
        assert_eq!(list[0]["end"].as_u64(), Some(2), "UTF-16 range covers VS16");
    }

    #[test]
    fn cluster_ranges_index_the_original_string_across_a_null() {
        // U+0000 is removed before shaping, but the caller's string still
        // counts it. The removed null folds into the preceding cluster, so the
        // second cluster still starts at the original index 2.
        let m = metrics("A\u{0000}B", "40px sans-serif");
        let list = clusters(&m);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["start"].as_u64(), Some(0));
        assert_eq!(list[0]["end"].as_u64(), Some(2));
        assert_eq!(list[1]["start"].as_u64(), Some(2));
        assert_eq!(list[1]["end"].as_u64(), Some(3));
    }

    #[test]
    fn clusters_follow_uax29_grapheme_boundaries() {
        // The WPT 2d.text.measure.text-clusters-split expectations: emoji and
        // their variation selectors stay together, and a ZWJ joins the
        // pictographs on both sides.
        let starts = |text: &str| -> Vec<u64> {
            let m = metrics(text, "50px serif");
            clusters(&m)
                .iter()
                .map(|c| c["start"].as_u64().expect("start"))
                .collect()
        };
        assert_eq!(
            starts("ABC \u{263A}\u{FE0F}\u{2764}\u{FE0F}"),
            [0, 1, 2, 3, 4, 6]
        );
        assert_eq!(starts("X\u{200D}Y"), [0, 2]);
        assert_eq!(starts("\u{1FFFD}\u{200D}\u{1FFFD}"), [0]);
    }
}
