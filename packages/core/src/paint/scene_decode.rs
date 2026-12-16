// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Decodes the KSC0 paint stream emitted by `scene_record`.
//! The encoder and decoder share wire constants. Decode errors identify
//! unsupported versions, unknown tags, and malformed or truncated input.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use kurbo::Point;

use crate::paint::scene_record::{
    fx_hash_u64, FILTER_COLOR_MATRIX, FILTER_DROP_SHADOW, FILTER_GAUSSIAN_BLUR,
    FONT_METADATA_BYTES, FONT_METADATA_HASH_BYTES, GLYPH_TEXT_RANGE_BYTES, HEADER_MAGIC,
    HEADER_SIZE, MAX_PATTERN_DEPTH, PAINT_GRADIENT, PAINT_IMAGE, PAINT_PATTERN,
    PAINT_SAME_AS_PREV, PAINT_SOLID, PATH_CLOSE, PATH_CURVE,
    PATH_END_TAG, PATH_LINE, PATH_MOVE, PATH_PREC_F32, PATH_PREC_Q3, PATH_PREC_RECT_F32,
    PATH_PREC_RECT_Q3, PATH_QUAD, Q3_PIXELS_PER_UNIT, RES_KIND_FONT_METADATA,
    RES_KIND_GLYPH_OUTLINE, RES_KIND_IMAGE, SCENE_RESOURCE_COUNT_BYTES, TAG_ALIASED,
    TAG_BACKDROP_FILTER, TAG_BOX_SHADOW, TAG_FILL, TAG_GLYPH_RUN, TAG_GLYPH_RUN_COMPACT,
    TAG_GLYPH_TEXT, TAG_LAYER_FILTER, TAG_PART, TAG_POP_LAYER, TAG_PUSH_CLIP_LAYER, TAG_PUSH_LAYER,
    TAG_PUSH_MASK_LAYER, TAG_RECT_CLIP, TAG_SCENE_META, TAG_STROKE, TAG_TEXT_RUN, TXFORM_FULL,
    TXFORM_IDENTITY, TXFORM_SAME_AS_PREV, TXFORM_TRANSLATE_F32, TXFORM_TRANSLATE_Q3, WIRE_VERSION,
};

/// Error returned when a KSC0 scene stream cannot be decoded.
/// Byte-level failures include the offset where parsing stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    ShortHeader { got: usize },
    BadMagic { got: [u8; 4] },
    UnsupportedVersion { got: u32, want: u32 },
    UnexpectedEof { offset: usize, needed: usize },
    UnknownOpTag { offset: usize, tag: u8 },
    UnknownPathTag { offset: usize, tag: u8 },
    UnknownPaintTag { offset: usize, tag: u8 },
    UnknownPartMarker { offset: usize, marker: u8 },
    InvalidGlyphText { offset: usize },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::ShortHeader { got } => {
                write!(
                    f,
                    "scene header short: got {} bytes, need {}",
                    got, HEADER_SIZE
                )
            }
            DecodeError::BadMagic { got } => {
                write!(
                    f,
                    "scene header magic mismatch: got {:?}, want {:?}",
                    got, HEADER_MAGIC
                )
            }
            DecodeError::UnsupportedVersion { got, want } => {
                write!(
                    f,
                    "scene wire version {} unsupported (this build handles {})",
                    got, want
                )
            }
            DecodeError::UnexpectedEof { offset, needed } => {
                write!(
                    f,
                    "scene truncated at offset {}: needed {} more bytes",
                    offset, needed
                )
            }
            DecodeError::UnknownOpTag { offset, tag } => {
                write!(f, "unknown op tag 0x{:02x} at offset {}", tag, offset)
            }
            DecodeError::UnknownPathTag { offset, tag } => {
                write!(f, "unknown path el tag 0x{:02x} at offset {}", tag, offset)
            }
            DecodeError::UnknownPaintTag { offset, tag } => {
                write!(f, "unknown paint tag 0x{:02x} at offset {}", tag, offset)
            }
            DecodeError::UnknownPartMarker { offset, marker } => {
                write!(
                    f,
                    "unknown part marker 0x{:02x} at offset {}",
                    marker, offset
                )
            }
            DecodeError::InvalidGlyphText { offset } => {
                write!(f, "invalid glyph text at offset {}", offset)
            }
        }
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneHeader {
    pub version: u32,
    pub viewport_w: u32,
    pub viewport_h: u32,
    pub scroll_x: u32,
    pub scroll_y: u32,
    pub op_count: u32,
    pub resource_offset: u32,
    pub render_top_y: u32,
    pub render_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Image,
    GlyphOutline,
    FontMetadata,
    Unknown(u8),
}

impl ResourceKind {
    fn from_u8(v: u8) -> Self {
        match v {
            RES_KIND_IMAGE => ResourceKind::Image,
            RES_KIND_GLYPH_OUTLINE => ResourceKind::GlyphOutline,
            RES_KIND_FONT_METADATA => ResourceKind::FontMetadata,
            other => ResourceKind::Unknown(other),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecodedResource {
    #[cfg(test)]
    pub content_hash: u64,
    pub width: u32,
    pub height: u32,
    pub format: u8,
    pub kind: ResourceKind,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DecodedFontMeta {
    pub blob_hash: u64,
    pub face_index: u32,
}

#[derive(Debug, Default, Clone)]
pub struct DecodedResources {
    pub by_hash: HashMap<u64, DecodedResource>,
    pub glyph_outlines: HashMap<u64, Vec<u8>>,
    pub font_meta: HashMap<u32, DecodedFontMeta>,
}

/// An image resource entry borrowed from the scene bytes instead of copied.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct BorrowedResource<'a> {
    pub width: u32,
    pub height: u32,
    pub format: u8,
    pub kind: ResourceKind,
    pub data: &'a [u8],
}

/// The resource table parsed with image payloads borrowing from the scene bytes.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[derive(Debug, Default, Clone)]
pub(crate) struct BorrowedResources<'a> {
    pub by_hash: HashMap<u64, BorrowedResource<'a>>,
    pub font_meta: HashMap<u32, DecodedFontMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecodedGradientStop {
    pub offset: f32,
    pub cs: u8,
    pub components: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodedGradientKind {
    Linear {
        start: (f32, f32),
        end: (f32, f32),
    },
    Radial {
        start_center: (f32, f32),
        start_radius: f32,
        end_center: (f32, f32),
        end_radius: f32,
    },
    Sweep {
        center: (f32, f32),
        start_angle: f32,
        end_angle: f32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedGradient {
    pub kind: DecodedGradientKind,
    pub extend: u8,
    pub interpolation_cs: u8,
    pub hue_direction: u8,
    pub interpolation_alpha_space: u8,
    pub stops: Arc<[DecodedGradientStop]>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecodedPaint {
    Solid {
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    },
    Gradient(DecodedGradient),
    Image {
        content_hash: u64,
    },
    Pattern {
        tile: [f32; 4],
        ops: Arc<[u8]>,
        ops_hash: u64,
    },
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl DecodedGradient {
    pub fn to_peniko_gradient(&self) -> peniko::Gradient {
        use peniko::color::HueDirection;
        use peniko::{
            Color, Extend, Gradient, GradientKind, InterpolationAlphaSpace, LinearGradientPosition,
            RadialGradientPosition, SweepGradientPosition,
        };
        let kind = match self.kind {
            DecodedGradientKind::Linear { start, end } => {
                GradientKind::Linear(LinearGradientPosition {
                    start: Point::new(start.0 as f64, start.1 as f64),
                    end: Point::new(end.0 as f64, end.1 as f64),
                })
            }
            DecodedGradientKind::Radial {
                start_center,
                start_radius,
                end_center,
                end_radius,
            } => GradientKind::Radial(RadialGradientPosition {
                start_center: Point::new(start_center.0 as f64, start_center.1 as f64),
                start_radius,
                end_center: Point::new(end_center.0 as f64, end_center.1 as f64),
                end_radius,
            }),
            DecodedGradientKind::Sweep {
                center,
                start_angle,
                end_angle,
            } => GradientKind::Sweep(SweepGradientPosition {
                center: Point::new(center.0 as f64, center.1 as f64),
                start_angle,
                end_angle,
            }),
        };
        let extend = match self.extend {
            0 => Extend::Pad,
            1 => Extend::Repeat,
            2 => Extend::Reflect,
            _ => Extend::Pad,
        };
        let interpolation_cs = color_space_tag_from_u8(self.interpolation_cs);
        let hue_direction = match self.hue_direction {
            0 => HueDirection::Shorter,
            1 => HueDirection::Longer,
            2 => HueDirection::Increasing,
            3 => HueDirection::Decreasing,
            _ => HueDirection::Shorter,
        };
        let interpolation_alpha_space = match self.interpolation_alpha_space {
            0 => InterpolationAlphaSpace::Premultiplied,
            1 => InterpolationAlphaSpace::Unpremultiplied,
            _ => InterpolationAlphaSpace::Premultiplied,
        };
        let mut g = Gradient {
            kind,
            extend,
            interpolation_cs,
            hue_direction,
            interpolation_alpha_space,
            stops: Default::default(),
        };
        if self.stops.len() > 4 {
            g.stops.0.reserve(self.stops.len());
        }
        for s in self.stops.iter() {
            let cs = color_space_tag_from_u8(s.cs);
            let dyn_color = peniko::color::DynamicColor {
                cs,
                flags: peniko::color::Flags::default(),
                components: s.components,
            };
            g.stops.0.push(peniko::ColorStop {
                offset: s.offset,
                color: dyn_color,
            });
        }
        let _ = Color::TRANSPARENT;
        g
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn color_space_tag_from_u8(v: u8) -> peniko::color::ColorSpaceTag {
    use peniko::color::ColorSpaceTag;
    match v {
        0 => ColorSpaceTag::Srgb,
        1 => ColorSpaceTag::LinearSrgb,
        2 => ColorSpaceTag::Lab,
        3 => ColorSpaceTag::Lch,
        4 => ColorSpaceTag::Hsl,
        5 => ColorSpaceTag::Hwb,
        6 => ColorSpaceTag::Oklab,
        7 => ColorSpaceTag::Oklch,
        8 => ColorSpaceTag::DisplayP3,
        9 => ColorSpaceTag::A98Rgb,
        10 => ColorSpaceTag::ProphotoRgb,
        11 => ColorSpaceTag::Rec2020,
        12 => ColorSpaceTag::AcesCg,
        13 => ColorSpaceTag::XyzD50,
        14 => ColorSpaceTag::XyzD65,
        15 => ColorSpaceTag::Aces2065_1,
        _ => ColorSpaceTag::Srgb,
    }
}

fn bytecount_utf8_chars(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| (**b as i8) >= -0x40).count()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodedPathEl {
    Move {
        x: f32,
        y: f32,
    },
    Line {
        x: f32,
        y: f32,
    },
    Quad {
        cx: f32,
        cy: f32,
        x: f32,
        y: f32,
    },
    Curve {
        c1x: f32,
        c1y: f32,
        c2x: f32,
        c2y: f32,
        x: f32,
        y: f32,
    },
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecodedTransform(pub [f32; 6]);

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl DecodedTransform {
    pub fn is_identity(&self) -> bool {
        let c = self.0;
        c[0] == 1.0 && c[1] == 0.0 && c[2] == 0.0 && c[3] == 1.0 && c[4] == 0.0 && c[5] == 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedCap {
    Butt,
    Round,
    Square,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedJoin {
    Miter,
    Round,
    Bevel,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedFillRule {
    NonZero,
    EvenOdd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenePart {
    Background,
    Border,
    Outline,
    TableBorder,
    TableRowBackground,
    TextDecoration,
    Marker,
    Checkbox { checked: bool },
    Radio { checked: bool },
    Unknown,
}

impl ScenePart {
    fn from_code(c: u8) -> Self {
        match c {
            0 => Self::Background,
            1 => Self::Border,
            2 => Self::Outline,
            3 => Self::TableBorder,
            4 => Self::TableRowBackground,
            5 => Self::TextDecoration,
            6 => Self::Marker,
            7 => Self::Checkbox { checked: false },
            8 => Self::Checkbox { checked: true },
            9 => Self::Radio { checked: false },
            10 => Self::Radio { checked: true },
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodedMaskMode {
    Alpha,
    Luminance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodedBoxShadowKind {
    Outset,
    OutsetUnclipped,
    Inset,
}

/// The arguments of `PaintScene::draw_box_shadow`. `radii` holds the x and y radius of the
/// top-left, top-right, bottom-right and bottom-left corners of the box, in that order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecodedBoxShadow {
    pub rect: [f32; 4],
    pub radii: [f32; 8],
    pub offset: (f32, f32),
    pub spread: f32,
    pub std_dev: f32,
    pub rgba: (u8, u8, u8, u8),
    pub kind: DecodedBoxShadowKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DecodedFilterEffect {
    GaussianBlur {
        std_deviation: f32,
        edge_mode: u8,
    },
    ColorMatrix {
        matrix: [f32; 20],
    },
    DropShadow {
        dx: f32,
        dy: f32,
        std_deviation: f32,
        rgba: [f32; 4],
        edge_mode: u8,
    },
}

pub trait SceneVisitor {
    fn on_push_layer(
        &mut self,
        blend_mix: u8,
        blend_compose: u8,
        alpha: f32,
        transform: DecodedTransform,
        clip_path: &[DecodedPathEl],
    );
    fn on_push_clip_layer(&mut self, transform: DecodedTransform, clip_path: &[DecodedPathEl]);
    /// Axis-aligned rectangle clip fast path. Default materializes the 5-element path.
    fn on_push_clip_rect(&mut self, transform: DecodedTransform, rect: [f32; 4]) {
        let els = rect_to_path_els(rect);
        self.on_push_clip_layer(transform, &els);
    }
    fn on_pop_layer(&mut self);
    fn on_fill(
        &mut self,
        fill_rule: DecodedFillRule,
        transform: DecodedTransform,
        brush_transform: Option<DecodedTransform>,
        paint: DecodedPaint,
        path: &[DecodedPathEl],
    );
    /// Axis-aligned rectangle fill fast path. Default materializes the 5-element path.
    fn on_fill_rect(
        &mut self,
        fill_rule: DecodedFillRule,
        transform: DecodedTransform,
        brush_transform: Option<DecodedTransform>,
        paint: DecodedPaint,
        rect: [f32; 4],
    ) {
        let els = rect_to_path_els(rect);
        self.on_fill(fill_rule, transform, brush_transform, paint, &els);
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "KSC0 Stroke fields stay separate and ordered in this visitor callback."
    )]
    fn on_stroke(
        &mut self,
        width: f32,
        miter_limit: f32,
        cap: DecodedCap,
        join: DecodedJoin,
        dash_offset: f32,
        dashes: &[f32],
        transform: DecodedTransform,
        brush_transform: Option<DecodedTransform>,
        paint: DecodedPaint,
        path: &[DecodedPathEl],
    );
    fn on_glyph_run(
        &mut self,
        font_id: u32,
        font_size: f32,
        normalized_coords: &[i16],
        transform: DecodedTransform,
        paint: DecodedPaint,
        glyphs: &[(u32, f32, f32)],
    );
    fn on_box_shadow(&mut self, _transform: DecodedTransform, _shadow: &DecodedBoxShadow) {}
    /// A mask layer clips like a clip layer, and what is drawn in it masks what is under it.
    fn on_push_mask_layer(
        &mut self,
        _mode: DecodedMaskMode,
        transform: DecodedTransform,
        clip_path: &[DecodedPathEl],
    ) {
        self.on_push_clip_layer(transform, clip_path);
    }
    /// The next fill or stroke is drawn without anti-aliasing.
    fn on_aliased(&mut self) {}
    /// The clip of the next clip or mask layer is a rectangle.
    fn on_rect_clip(&mut self) {}
    #[allow(
        clippy::too_many_arguments,
        reason = "KSC0 TextRun fields stay separate and ordered in this visitor callback."
    )]
    fn on_text_run(
        &mut self,
        _font_id: u32,
        _font_size: f32,
        _normalized_coords: &[i16],
        _transform: DecodedTransform,
        _rgba: (u8, u8, u8, u8),
        _start_x_q3: i16,
        _start_y_q3: i16,
        _text_utf8: &[u8],
        _kerns: &[(u16, i8)],
        _flags: u8,
    ) {
    }

    fn on_op_bytes(&mut self, _tag: u8, _bytes: usize) {}

    fn on_part_begin(&mut self, _node_id: u64, _part: ScenePart) {}
    fn on_part_end(&mut self) {}

    /// The source text of the next glyph run: per glyph, a byte range of `text`.
    fn on_glyph_text(&mut self, _text: &str, _glyph_ranges: &[core::ops::Range<usize>]) {}

    /// CSS filter chain attached to the immediately following `on_push_layer`.
    fn on_layer_filter(&mut self, _effects: &[DecodedFilterEffect]) {}

    /// CSS backdrop-filter chain attached to the immediately following `on_push_layer`.
    fn on_backdrop_filter(&mut self, _effects: &[DecodedFilterEffect]) {}
}

pub fn parse_header(bytes: &[u8]) -> Result<SceneHeader, DecodeError> {
    if bytes.len() < HEADER_SIZE {
        return Err(DecodeError::ShortHeader { got: bytes.len() });
    }
    let mut magic = [0u8; 4];
    magic.copy_from_slice(&bytes[0..4]);
    if magic != HEADER_MAGIC {
        return Err(DecodeError::BadMagic { got: magic });
    }
    let version = u32_le(&bytes[4..8]);
    if version != WIRE_VERSION {
        return Err(DecodeError::UnsupportedVersion {
            got: version,
            want: WIRE_VERSION,
        });
    }
    Ok(SceneHeader {
        version,
        viewport_w: u32_le(&bytes[8..12]),
        viewport_h: u32_le(&bytes[12..16]),
        scroll_x: u32_le(&bytes[16..20]),
        scroll_y: u32_le(&bytes[20..24]),
        op_count: u32_le(&bytes[24..28]),
        resource_offset: u32_le(&bytes[28..32]),
        render_top_y: u32_le(&bytes[32..36]),
        render_h: u32_le(&bytes[36..40]),
    })
}

pub fn parse_resources(
    bytes: &[u8],
    header: &SceneHeader,
) -> Result<DecodedResources, DecodeError> {
    parse_resource_table(bytes, header, true)
}

pub(crate) fn parse_resource_refs(
    bytes: &[u8],
    header: &SceneHeader,
) -> Result<DecodedResources, DecodeError> {
    parse_resource_table(bytes, header, false)
}

/// Walks the resource table once, returning font metadata and handing every other
/// entry to `on_entry` with its payload slice when the caller asked for inline data.
fn walk_resource_table<'a>(
    bytes: &'a [u8],
    header: &SceneHeader,
    include_inline_data: bool,
    mut on_entry: impl FnMut(u64, u32, u32, ResourceKind, u8, &'a [u8]),
) -> Result<HashMap<u32, DecodedFontMeta>, DecodeError> {
    let mut font_meta = HashMap::new();
    if header.resource_offset == 0 {
        return Ok(font_meta);
    }
    let off = header.resource_offset as usize;
    if off < HEADER_SIZE {
        return Err(DecodeError::UnexpectedEof {
            offset: off,
            needed: HEADER_SIZE - off,
        });
    }
    let count_bytes = SCENE_RESOURCE_COUNT_BYTES;
    if off > bytes.len() || bytes.len() - off < count_bytes {
        return Err(DecodeError::UnexpectedEof {
            offset: off,
            needed: count_bytes,
        });
    }
    let mut cur = Cursor {
        buf: bytes,
        pos: off,
        last_transform: None,
        last_paint: None,
        #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
        last_paint_opaque: None,
    };
    let count = cur.read_u32()? as usize;
    for _ in 0..count {
        let hash = cur.read_u64()?;
        let width = cur.read_u32()?;
        let height = cur.read_u32()?;
        let kind_byte = cur.read_u8()?;
        let format = cur.read_u8()?;
        let _ = cur.read_u8()?;
        let _ = cur.read_u8()?;
        let byte_len = cur.read_u32()? as usize;
        cur.need(byte_len)?;
        let kind = ResourceKind::from_u8(kind_byte);
        let data = &bytes[cur.pos..cur.pos + byte_len];
        cur.pos += byte_len;
        if kind == ResourceKind::FontMetadata {
            let font_id = hash as u32;
            let (blob_hash, face_index) = if data.len() >= FONT_METADATA_BYTES {
                let mut buf = [0u8; FONT_METADATA_HASH_BYTES];
                buf.copy_from_slice(&data[8..16]);
                let blob_hash = u64::from_le_bytes(buf);
                let mut ibuf = [0u8; 4];
                ibuf.copy_from_slice(&data[16..20]);
                (blob_hash, u32::from_le_bytes(ibuf))
            } else {
                (0, 0)
            };
            font_meta.insert(
                font_id,
                DecodedFontMeta {
                    blob_hash,
                    face_index,
                },
            );
            continue;
        }
        let payload = if include_inline_data || (kind == ResourceKind::Image && format == 2) {
            data
        } else {
            &[]
        };
        on_entry(hash, width, height, kind, format, payload);
    }
    Ok(font_meta)
}

/// Parses the resource table like `parse_resources`, borrowing image payloads from `bytes`.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) fn parse_resources_borrowed<'a>(
    bytes: &'a [u8],
    header: &SceneHeader,
) -> Result<BorrowedResources<'a>, DecodeError> {
    let mut out = BorrowedResources::default();
    let font_meta = walk_resource_table(
        bytes,
        header,
        true,
        |hash, width, height, kind, format, data| {
            if kind == ResourceKind::Image {
                out.by_hash.insert(
                    hash,
                    BorrowedResource {
                        width,
                        height,
                        format,
                        kind,
                        data,
                    },
                );
            }
        },
    )?;
    out.font_meta = font_meta;
    Ok(out)
}

fn parse_resource_table(
    bytes: &[u8],
    header: &SceneHeader,
    include_inline_data: bool,
) -> Result<DecodedResources, DecodeError> {
    let mut out = DecodedResources::default();
    let font_meta = walk_resource_table(
        bytes,
        header,
        include_inline_data,
        |hash, width, height, kind, format, data| {
            let entry = DecodedResource {
                #[cfg(test)]
                content_hash: hash,
                width,
                height,
                format,
                kind,
                data: data.to_vec(),
            };
            match kind {
                ResourceKind::Image => {
                    out.by_hash.insert(hash, entry);
                }
                ResourceKind::GlyphOutline => {
                    if include_inline_data {
                        out.glyph_outlines.insert(hash, entry.data);
                    }
                }
                ResourceKind::FontMetadata | ResourceKind::Unknown(_) => {}
            }
        },
    )?;
    out.font_meta = font_meta;
    Ok(out)
}

fn read_layer_filter(
    cur: &mut Cursor<'_>,
    out: &mut Vec<DecodedFilterEffect>,
) -> Result<(), DecodeError> {
    let count = cur.read_u8()? as usize;
    out.clear();
    out.reserve(count);
    for _ in 0..count {
        let kind_offset = cur.pos;
        let kind = cur.read_u8()?;
        let effect = match kind {
            FILTER_GAUSSIAN_BLUR => DecodedFilterEffect::GaussianBlur {
                std_deviation: cur.read_f32()?,
                edge_mode: cur.read_u8()?,
            },
            FILTER_COLOR_MATRIX => {
                let mut matrix = [0.0f32; 20];
                for v in &mut matrix {
                    *v = cur.read_f32()?;
                }
                DecodedFilterEffect::ColorMatrix { matrix }
            }
            FILTER_DROP_SHADOW => DecodedFilterEffect::DropShadow {
                dx: cur.read_f32()?,
                dy: cur.read_f32()?,
                std_deviation: cur.read_f32()?,
                rgba: [
                    cur.read_f32()?,
                    cur.read_f32()?,
                    cur.read_f32()?,
                    cur.read_f32()?,
                ],
                edge_mode: cur.read_u8()?,
            },
            _ => {
                return Err(DecodeError::UnknownOpTag {
                    offset: kind_offset,
                    tag: kind,
                });
            }
        };
        out.push(effect);
    }
    Ok(())
}

#[inline]
fn rect_to_path_els(r: [f32; 4]) -> [DecodedPathEl; 5] {
    [
        DecodedPathEl::Move { x: r[0], y: r[1] },
        DecodedPathEl::Line { x: r[2], y: r[1] },
        DecodedPathEl::Line { x: r[2], y: r[3] },
        DecodedPathEl::Line { x: r[0], y: r[3] },
        DecodedPathEl::Close,
    ]
}

/// Reads the leading `TAG_SCENE_META` flags word if present at the start of the op stream.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) fn peek_scene_meta(bytes: &[u8], header: &SceneHeader) -> Option<u32> {
    let op_stream_end = if header.resource_offset != 0 {
        header.resource_offset as usize
    } else {
        bytes.len()
    };
    if op_stream_end > bytes.len() || op_stream_end < HEADER_SIZE + 5 {
        return None;
    }
    if bytes[HEADER_SIZE] == TAG_SCENE_META {
        Some(u32_le(&bytes[HEADER_SIZE + 1..HEADER_SIZE + 5]))
    } else {
        None
    }
}

/// Decodes a framed KSC0 scene into `visitor`.
/// The visitor is `dyn` so the op loop is compiled once rather than once per visitor type,
/// which also stops each visitor callback from being inlined into every arm of the loop.
pub fn decode(bytes: &[u8], visitor: &mut dyn SceneVisitor) -> Result<SceneHeader, DecodeError> {
    let header = parse_header(bytes)?;
    let op_stream_end = if header.resource_offset != 0 {
        header.resource_offset as usize
    } else {
        bytes.len()
    };
    if op_stream_end < HEADER_SIZE {
        return Err(DecodeError::UnexpectedEof {
            offset: op_stream_end,
            needed: HEADER_SIZE - op_stream_end,
        });
    }
    if op_stream_end > bytes.len() {
        return Err(DecodeError::UnexpectedEof {
            offset: bytes.len(),
            needed: op_stream_end - bytes.len(),
        });
    }
    decode_op_stream(&bytes[..op_stream_end], HEADER_SIZE, visitor)?;
    Ok(header)
}

/// Decodes a raw op stream slice (such as an embedded `DecodedPaint::Pattern` sub-scene).
pub(crate) fn decode_sub_ops(
    ops: &[u8],
    visitor: &mut dyn SceneVisitor,
) -> Result<(), DecodeError> {
    decode_op_stream(ops, 0, visitor)
}

fn decode_op_stream(
    buf: &[u8],
    start_pos: usize,
    visitor: &mut dyn SceneVisitor,
) -> Result<(), DecodeError> {
    let mut cur = Cursor {
        buf,
        pos: start_pos,
        last_transform: None,
        last_paint: None,
        #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
        last_paint_opaque: None,
    };
    let mut path_scratch: Vec<DecodedPathEl> = Vec::with_capacity(64);
    let mut glyph_scratch: Vec<(u32, f32, f32)> = Vec::with_capacity(64);
    let mut dash_scratch: Vec<f32> = Vec::with_capacity(8);
    let mut coord_scratch: Vec<i16> = Vec::with_capacity(8);
    let mut text_range_scratch: Vec<core::ops::Range<usize>> = Vec::new();
    let mut filter_scratch: Vec<DecodedFilterEffect> = Vec::new();
    let mut kern_scratch: Vec<(u16, i8)> = Vec::new();

    while cur.pos < cur.buf.len() {
        let op_start = cur.pos;
        let tag = cur.read_u8()?;
        match tag {
            TAG_SCENE_META => {
                let _ = cur.read_u32()?;
            }
            TAG_PUSH_LAYER => {
                let blend = cur.read_u16()?;
                let alpha = cur.read_f32()?;
                let t = cur.read_transform()?;
                path_scratch.clear();
                cur.read_path(&mut path_scratch)?;
                visitor.on_push_layer(
                    (blend & 0xff) as u8,
                    (blend >> 8) as u8,
                    alpha,
                    t,
                    &path_scratch,
                );
            }
            TAG_PUSH_CLIP_LAYER => {
                let t = cur.read_transform()?;
                path_scratch.clear();
                if let Some(rect) = cur.read_path_or_rect(&mut path_scratch)? {
                    visitor.on_push_clip_rect(t, rect);
                } else {
                    visitor.on_push_clip_layer(t, &path_scratch);
                }
            }
            TAG_POP_LAYER => visitor.on_pop_layer(),
            TAG_FILL => {
                let rule = match cur.read_u8()? {
                    0 => DecodedFillRule::NonZero,
                    _ => DecodedFillRule::EvenOdd,
                };
                let t = cur.read_transform()?;
                let bt = cur.read_brush_transform()?;
                let paint = cur.read_paint()?;
                path_scratch.clear();
                if let Some(rect) = cur.read_path_or_rect(&mut path_scratch)? {
                    visitor.on_fill_rect(rule, t, bt, paint, rect);
                } else {
                    visitor.on_fill(rule, t, bt, paint, &path_scratch);
                }
            }
            TAG_STROKE => {
                let width = cur.read_f32()?;
                let miter = cur.read_f32()?;
                let cap = match cur.read_u8()? {
                    0 => DecodedCap::Butt,
                    1 => DecodedCap::Round,
                    _ => DecodedCap::Square,
                };
                let join = match cur.read_u8()? {
                    0 => DecodedJoin::Miter,
                    1 => DecodedJoin::Round,
                    _ => DecodedJoin::Bevel,
                };
                let dash_offset = cur.read_f32()?;
                let dash_len = cur.read_u8()? as usize;
                dash_scratch.clear();
                dash_scratch.reserve(dash_len);
                for _ in 0..dash_len {
                    dash_scratch.push(cur.read_f32()?);
                }
                let t = cur.read_transform()?;
                let bt = cur.read_brush_transform()?;
                let paint = cur.read_paint()?;
                path_scratch.clear();
                cur.read_path(&mut path_scratch)?;
                visitor.on_stroke(
                    width,
                    miter,
                    cap,
                    join,
                    dash_offset,
                    &dash_scratch,
                    t,
                    bt,
                    paint,
                    &path_scratch,
                );
            }
            TAG_GLYPH_RUN => {
                let (font_id, size, t) = read_glyph_run_header(&mut cur, &mut coord_scratch)?;
                let paint = cur.read_paint()?;
                let n = cur.read_u32()? as usize;
                cur.need(n.saturating_mul(12))?;
                glyph_scratch.clear();
                glyph_scratch.reserve(n);
                for _ in 0..n {
                    let id = cur.read_u32()?;
                    let x = cur.read_f32()?;
                    let y = cur.read_f32()?;
                    glyph_scratch.push((id, x, y));
                }
                visitor.on_glyph_run(font_id, size, &coord_scratch, t, paint, &glyph_scratch);
            }
            TAG_GLYPH_RUN_COMPACT => {
                let (font_id, size, t) = read_glyph_run_header(&mut cur, &mut coord_scratch)?;
                let paint = cur.read_paint()?;
                let y = cur.read_f32()?;
                let n = cur.read_u32()? as usize;
                cur.need(n.saturating_mul(6))?;
                glyph_scratch.clear();
                glyph_scratch.reserve(n);
                for _ in 0..n {
                    let id = cur.read_u16()? as u32;
                    let x = cur.read_f32()?;
                    glyph_scratch.push((id, x, y));
                }
                visitor.on_glyph_run(font_id, size, &coord_scratch, t, paint, &glyph_scratch);
            }
            TAG_BOX_SHADOW => {
                let t = cur.read_transform()?;
                let mut rect = [0.0; 4];
                for v in &mut rect {
                    *v = cur.read_f32()?;
                }
                let mut radii = [0.0; 8];
                for v in &mut radii {
                    *v = cur.read_f32()?;
                }
                let offset = (cur.read_f32()?, cur.read_f32()?);
                let spread = cur.read_f32()?;
                let std_dev = cur.read_f32()?;
                let rgba = (
                    cur.read_u8()?,
                    cur.read_u8()?,
                    cur.read_u8()?,
                    cur.read_u8()?,
                );
                let kind = match cur.read_u8()? {
                    1 => DecodedBoxShadowKind::OutsetUnclipped,
                    2 => DecodedBoxShadowKind::Inset,
                    _ => DecodedBoxShadowKind::Outset,
                };
                let shadow = DecodedBoxShadow {
                    rect,
                    radii,
                    offset,
                    spread,
                    std_dev,
                    rgba,
                    kind,
                };
                visitor.on_box_shadow(t, &shadow);
            }
            TAG_PUSH_MASK_LAYER => {
                let mode = match cur.read_u8()? {
                    1 => DecodedMaskMode::Luminance,
                    _ => DecodedMaskMode::Alpha,
                };
                let t = cur.read_transform()?;
                path_scratch.clear();
                cur.read_path(&mut path_scratch)?;
                visitor.on_push_mask_layer(mode, t, &path_scratch);
            }
            TAG_ALIASED => visitor.on_aliased(),
            TAG_RECT_CLIP => visitor.on_rect_clip(),
            TAG_PART => {
                let marker_offset = cur.pos;
                match cur.read_u8()? {
                    1 => {
                        let node_id = cur.read_u64()?;
                        let part = ScenePart::from_code(cur.read_u8()?);
                        visitor.on_part_begin(node_id, part);
                    }
                    0 => visitor.on_part_end(),
                    marker => {
                        return Err(DecodeError::UnknownPartMarker {
                            offset: marker_offset,
                            marker,
                        });
                    }
                }
            }
            TAG_GLYPH_TEXT => {
                let text_offset = cur.pos;
                let text_len = cur.read_u32()? as usize;
                cur.need(text_len)?;
                let text =
                    std::str::from_utf8(&cur.buf[cur.pos..cur.pos + text_len]).map_err(|_| {
                        DecodeError::InvalidGlyphText {
                            offset: text_offset,
                        }
                    })?;
                cur.pos += text_len;
                let n = cur.read_u32()? as usize;
                cur.need(n.saturating_mul(GLYPH_TEXT_RANGE_BYTES))?;
                text_range_scratch.clear();
                text_range_scratch.reserve(n);
                for _ in 0..n {
                    let start = cur.read_u32()? as usize;
                    let end = cur.read_u32()? as usize;
                    if text.get(start..end).is_none() {
                        return Err(DecodeError::InvalidGlyphText {
                            offset: text_offset,
                        });
                    }
                    text_range_scratch.push(start..end);
                }
                visitor.on_glyph_text(text, &text_range_scratch);
            }
            TAG_LAYER_FILTER => {
                read_layer_filter(&mut cur, &mut filter_scratch)?;
                visitor.on_layer_filter(&filter_scratch);
            }
            TAG_BACKDROP_FILTER => {
                read_layer_filter(&mut cur, &mut filter_scratch)?;
                visitor.on_backdrop_filter(&filter_scratch);
            }
            TAG_TEXT_RUN => {
                let font_id = cur.read_u32()?;
                let size = cur.read_f32()?;
                let coord_len = cur.read_u16()? as usize;
                coord_scratch.clear();
                coord_scratch.reserve(coord_len);
                for _ in 0..coord_len {
                    coord_scratch.push(cur.read_i16()?);
                }
                let t = cur.read_transform()?;
                let paint = cur.read_paint()?;
                let rgba = match paint {
                    DecodedPaint::Solid { r, g, b, a } => (r, g, b, a),
                    _ => {
                        return Err(DecodeError::UnknownPaintTag {
                            offset: cur.pos,
                            tag: PAINT_SOLID,
                        })
                    }
                };
                let start_x_q3 = cur.read_i16()?;
                let start_y_q3 = cur.read_i16()?;
                let text_len = cur.read_u16()? as usize;
                cur.need(text_len)?;
                let text_start = cur.pos;
                cur.pos += text_len;
                let kern_count = cur.read_u16()? as usize;
                cur.need(kern_count.saturating_mul(3))?;
                kern_scratch.clear();
                kern_scratch.reserve(kern_count);
                for _ in 0..kern_count {
                    let idx = cur.read_u16()?;
                    let dx = cur.read_u8()? as i8;
                    kern_scratch.push((idx, dx));
                }
                let flags = cur.read_u8()?;
                visitor.on_text_run(
                    font_id,
                    size,
                    &coord_scratch,
                    t,
                    rgba,
                    start_x_q3,
                    start_y_q3,
                    &cur.buf[text_start..text_start + text_len],
                    &kern_scratch,
                    flags,
                );
            }
            _ => {
                return Err(DecodeError::UnknownOpTag {
                    offset: cur.pos - 1,
                    tag,
                });
            }
        }
        let stat_tag = if tag == TAG_GLYPH_RUN_COMPACT {
            TAG_GLYPH_RUN
        } else {
            tag
        };
        visitor.on_op_bytes(stat_tag, cur.pos - op_start);
    }
    Ok(())
}

/// Reads the font id, size, variation coords and transform shared by both glyph-run tags.
fn read_glyph_run_header(
    cur: &mut Cursor<'_>,
    coord_scratch: &mut Vec<i16>,
) -> Result<(u32, f32, DecodedTransform), DecodeError> {
    let font_id = cur.read_u32()?;
    let size = cur.read_f32()?;
    let coord_len = cur.read_u16()? as usize;
    coord_scratch.clear();
    coord_scratch.reserve(coord_len);
    for _ in 0..coord_len {
        coord_scratch.push(cur.read_i16()?);
    }
    let t = cur.read_transform()?;
    Ok((font_id, size, t))
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
    last_transform: Option<[f32; 6]>,
    last_paint: Option<DecodedPaint>,
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    last_paint_opaque: Option<bool>,
}

impl<'a> Cursor<'a> {
    #[inline(always)]
    fn need(&self, n: usize) -> Result<(), DecodeError> {
        if self.pos > self.buf.len() || n > self.buf.len() - self.pos {
            Err(DecodeError::UnexpectedEof {
                offset: self.pos,
                needed: n,
            })
        } else {
            Ok(())
        }
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    #[inline(always)]
    fn skip(&mut self, n: usize) -> Result<(), DecodeError> {
        self.need(n)?;
        self.pos += n;
        Ok(())
    }
    #[inline(always)]
    fn read_u8(&mut self) -> Result<u8, DecodeError> {
        self.need(1)?;
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }
    #[inline(always)]
    fn read_u16(&mut self) -> Result<u16, DecodeError> {
        self.need(2)?;
        let p = self.pos;
        let v = u16::from_le_bytes([self.buf[p], self.buf[p + 1]]);
        self.pos = p + 2;
        Ok(v)
    }
    #[inline(always)]
    fn read_u32(&mut self) -> Result<u32, DecodeError> {
        self.need(4)?;
        let p = self.pos;
        let v = u32::from_le_bytes([
            self.buf[p],
            self.buf[p + 1],
            self.buf[p + 2],
            self.buf[p + 3],
        ]);
        self.pos = p + 4;
        Ok(v)
    }
    #[inline(always)]
    fn read_u64(&mut self) -> Result<u64, DecodeError> {
        self.need(8)?;
        let s = &self.buf[self.pos..self.pos + 8];
        self.pos += 8;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    #[inline(always)]
    fn read_i16(&mut self) -> Result<i16, DecodeError> {
        self.need(2)?;
        let p = self.pos;
        let v = i16::from_le_bytes([self.buf[p], self.buf[p + 1]]);
        self.pos = p + 2;
        Ok(v)
    }
    #[inline(always)]
    fn read_f32(&mut self) -> Result<f32, DecodeError> {
        self.need(4)?;
        let p = self.pos;
        let v = f32_le(&self.buf[p..p + 4]);
        self.pos = p + 4;
        Ok(v)
    }
    #[inline]
    fn read_transform(&mut self) -> Result<DecodedTransform, DecodeError> {
        let flag = self.read_u8()?;
        match flag {
            TXFORM_IDENTITY => {
                let ident = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                self.last_transform = Some(ident);
                Ok(DecodedTransform(ident))
            }
            TXFORM_SAME_AS_PREV => {
                let prev = self.last_transform.ok_or(DecodeError::UnknownPathTag {
                    offset: self.pos - 1,
                    tag: TXFORM_SAME_AS_PREV,
                })?;
                Ok(DecodedTransform(prev))
            }
            TXFORM_FULL => {
                self.need(24)?;
                let s = &self.buf[self.pos..self.pos + 24];
                self.pos += 24;
                let c = [
                    f32_le(&s[0..4]),
                    f32_le(&s[4..8]),
                    f32_le(&s[8..12]),
                    f32_le(&s[12..16]),
                    f32_le(&s[16..20]),
                    f32_le(&s[20..24]),
                ];
                self.last_transform = Some(c);
                Ok(DecodedTransform(c))
            }
            TXFORM_TRANSLATE_Q3 => {
                self.need(4)?;
                let s = &self.buf[self.pos..self.pos + 4];
                self.pos += 4;
                let c = [1.0, 0.0, 0.0, 1.0, q3_le(&s[0..2]), q3_le(&s[2..4])];
                self.last_transform = Some(c);
                Ok(DecodedTransform(c))
            }
            TXFORM_TRANSLATE_F32 => {
                self.need(8)?;
                let s = &self.buf[self.pos..self.pos + 8];
                self.pos += 8;
                let c = [1.0, 0.0, 0.0, 1.0, f32_le(&s[0..4]), f32_le(&s[4..8])];
                self.last_transform = Some(c);
                Ok(DecodedTransform(c))
            }
            _ => Err(DecodeError::UnknownPathTag {
                offset: self.pos - 1,
                tag: flag,
            }),
        }
    }
    #[inline]
    fn read_brush_transform(&mut self) -> Result<Option<DecodedTransform>, DecodeError> {
        let flag = self.read_u8()?;
        match flag {
            0 => Ok(None),
            1 => {
                self.need(24)?;
                let s = &self.buf[self.pos..self.pos + 24];
                self.pos += 24;
                Ok(Some(DecodedTransform([
                    f32_le(&s[0..4]),
                    f32_le(&s[4..8]),
                    f32_le(&s[8..12]),
                    f32_le(&s[12..16]),
                    f32_le(&s[16..20]),
                    f32_le(&s[20..24]),
                ])))
            }
            _ => Err(DecodeError::UnknownPathTag {
                offset: self.pos - 1,
                tag: flag,
            }),
        }
    }
    #[inline]
    fn read_paint(&mut self) -> Result<DecodedPaint, DecodeError> {
        let tag = self.read_u8()?;
        let paint = match tag {
            PAINT_SAME_AS_PREV => {
                let offset = self.pos - 1;
                let Some(prev) = self.last_paint.as_ref() else {
                    return Err(DecodeError::UnknownPaintTag { offset, tag });
                };
                let paint = prev.clone();
                return Ok(paint);
            }
            PAINT_SOLID => {
                self.need(4)?;
                let s = &self.buf[self.pos..self.pos + 4];
                self.pos += 4;
                DecodedPaint::Solid {
                    r: s[0],
                    g: s[1],
                    b: s[2],
                    a: s[3],
                }
            }
            PAINT_GRADIENT => {
                self.need(5)?;
                let hdr = &self.buf[self.pos..self.pos + 5];
                self.pos += 5;
                let kind_tag = hdr[0];
                let extend = hdr[1];
                let interpolation_cs = hdr[2];
                let hue_direction = hdr[3];
                let interpolation_alpha_space = hdr[4];
                let kind = match kind_tag {
                    0 => {
                        self.need(16)?;
                        let s = &self.buf[self.pos..self.pos + 16];
                        self.pos += 16;
                        DecodedGradientKind::Linear {
                            start: (f32_le(&s[0..4]), f32_le(&s[4..8])),
                            end: (f32_le(&s[8..12]), f32_le(&s[12..16])),
                        }
                    }
                    1 => {
                        self.need(24)?;
                        let s = &self.buf[self.pos..self.pos + 24];
                        self.pos += 24;
                        DecodedGradientKind::Radial {
                            start_center: (f32_le(&s[0..4]), f32_le(&s[4..8])),
                            start_radius: f32_le(&s[8..12]),
                            end_center: (f32_le(&s[12..16]), f32_le(&s[16..20])),
                            end_radius: f32_le(&s[20..24]),
                        }
                    }
                    2 => {
                        self.need(16)?;
                        let s = &self.buf[self.pos..self.pos + 16];
                        self.pos += 16;
                        DecodedGradientKind::Sweep {
                            center: (f32_le(&s[0..4]), f32_le(&s[4..8])),
                            start_angle: f32_le(&s[8..12]),
                            end_angle: f32_le(&s[12..16]),
                        }
                    }
                    _ => {
                        return Err(DecodeError::UnknownPaintTag {
                            offset: self.pos - 5,
                            tag: kind_tag,
                        });
                    }
                };
                let stop_count = self.read_u16()? as usize;
                let stop_bytes = stop_count.saturating_mul(21);
                self.need(stop_bytes)?;
                let mut stops = Vec::with_capacity(stop_count);
                let mut off = self.pos;
                for _ in 0..stop_count {
                    let s = &self.buf[off..off + 21];
                    off += 21;
                    stops.push(DecodedGradientStop {
                        offset: f32_le(&s[0..4]),
                        cs: s[4],
                        components: [
                            f32_le(&s[5..9]),
                            f32_le(&s[9..13]),
                            f32_le(&s[13..17]),
                            f32_le(&s[17..21]),
                        ],
                    });
                }
                self.pos = off;
                DecodedPaint::Gradient(DecodedGradient {
                    kind,
                    extend,
                    interpolation_cs,
                    hue_direction,
                    interpolation_alpha_space,
                    stops: Arc::from(stops),
                })
            }
            PAINT_IMAGE => {
                let content_hash = self.read_u64()?;
                DecodedPaint::Image { content_hash }
            }
            PAINT_PATTERN => {
                self.need(20)?;
                let s = &self.buf[self.pos..self.pos + 20];
                self.pos += 20;
                let tile = [
                    f32_le(&s[0..4]),
                    f32_le(&s[4..8]),
                    f32_le(&s[8..12]),
                    f32_le(&s[12..16]),
                ];
                let sub_len = u32_le(&s[16..20]) as usize;
                self.need(sub_len)?;
                let slice = &self.buf[self.pos..self.pos + sub_len];
                let ops_hash = fx_hash_u64(slice);
                let ops: Arc<[u8]> = slice.into();
                self.pos += sub_len;
                DecodedPaint::Pattern {
                    tile,
                    ops,
                    ops_hash,
                }
            }
            _ => {
                return Err(DecodeError::UnknownPaintTag {
                    offset: self.pos - 1,
                    tag,
                });
            }
        };
        self.last_paint = Some(paint.clone());
        Ok(paint)
    }
    #[inline]
    fn read_path_or_rect(
        &mut self,
        out: &mut Vec<DecodedPathEl>,
    ) -> Result<Option<[f32; 4]>, DecodeError> {
        let prec = self.read_u8()?;
        match prec {
            PATH_PREC_Q3 => {
                self.read_path_impl::<true>(out)?;
                Ok(None)
            }
            PATH_PREC_F32 => {
                self.read_path_impl::<false>(out)?;
                Ok(None)
            }
            PATH_PREC_RECT_Q3 => {
                self.need(8)?;
                let s = &self.buf[self.pos..self.pos + 8];
                self.pos += 8;
                Ok(Some([
                    q3_le(&s[0..2]),
                    q3_le(&s[2..4]),
                    q3_le(&s[4..6]),
                    q3_le(&s[6..8]),
                ]))
            }
            PATH_PREC_RECT_F32 => {
                self.need(16)?;
                let s = &self.buf[self.pos..self.pos + 16];
                self.pos += 16;
                Ok(Some([
                    f32_le(&s[0..4]),
                    f32_le(&s[4..8]),
                    f32_le(&s[8..12]),
                    f32_le(&s[12..16]),
                ]))
            }
            _ => Err(DecodeError::UnknownPathTag {
                offset: self.pos - 1,
                tag: prec,
            }),
        }
    }
    fn read_path(&mut self, out: &mut Vec<DecodedPathEl>) -> Result<(), DecodeError> {
        if let Some(rect) = self.read_path_or_rect(out)? {
            out.extend_from_slice(&rect_to_path_els(rect));
        }
        Ok(())
    }
    fn read_path_impl<const Q3: bool>(
        &mut self,
        out: &mut Vec<DecodedPathEl>,
    ) -> Result<(), DecodeError> {
        #[inline(always)]
        fn coord<const Q3: bool>(bytes: &[u8]) -> f32 {
            if Q3 {
                q3_le(bytes)
            } else {
                f32_le(bytes)
            }
        }
        let w = if Q3 { 2 } else { 4 };
        loop {
            let tag = self.read_u8()?;
            match tag {
                PATH_MOVE => {
                    self.need(w * 2)?;
                    let s = &self.buf[self.pos..self.pos + w * 2];
                    self.pos += w * 2;
                    out.push(DecodedPathEl::Move {
                        x: coord::<Q3>(&s[0..w]),
                        y: coord::<Q3>(&s[w..w * 2]),
                    });
                }
                PATH_LINE => {
                    self.need(w * 2)?;
                    let s = &self.buf[self.pos..self.pos + w * 2];
                    self.pos += w * 2;
                    out.push(DecodedPathEl::Line {
                        x: coord::<Q3>(&s[0..w]),
                        y: coord::<Q3>(&s[w..w * 2]),
                    });
                }
                PATH_QUAD => {
                    self.need(w * 4)?;
                    let s = &self.buf[self.pos..self.pos + w * 4];
                    self.pos += w * 4;
                    out.push(DecodedPathEl::Quad {
                        cx: coord::<Q3>(&s[0..w]),
                        cy: coord::<Q3>(&s[w..w * 2]),
                        x: coord::<Q3>(&s[w * 2..w * 3]),
                        y: coord::<Q3>(&s[w * 3..w * 4]),
                    });
                }
                PATH_CURVE => {
                    self.need(w * 6)?;
                    let s = &self.buf[self.pos..self.pos + w * 6];
                    self.pos += w * 6;
                    out.push(DecodedPathEl::Curve {
                        c1x: coord::<Q3>(&s[0..w]),
                        c1y: coord::<Q3>(&s[w..w * 2]),
                        c2x: coord::<Q3>(&s[w * 2..w * 3]),
                        c2y: coord::<Q3>(&s[w * 3..w * 4]),
                        x: coord::<Q3>(&s[w * 4..w * 5]),
                        y: coord::<Q3>(&s[w * 5..w * 6]),
                    });
                }
                PATH_CLOSE => out.push(DecodedPathEl::Close),
                PATH_END_TAG => return Ok(()),
                _ => {
                    return Err(DecodeError::UnknownPathTag {
                        offset: self.pos - 1,
                        tag,
                    });
                }
            }
        }
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    #[inline]
    fn skip_brush_transform(&mut self) -> Result<(), DecodeError> {
        let flag = self.read_u8()?;
        match flag {
            0 => Ok(()),
            1 => self.skip(24),
            _ => Err(DecodeError::UnknownPathTag {
                offset: self.pos - 1,
                tag: flag,
            }),
        }
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    #[inline]
    fn skip_paint(&mut self) -> Result<bool, DecodeError> {
        let tag = self.read_u8()?;
        let opaque = match tag {
            PAINT_SAME_AS_PREV => {
                return self.last_paint_opaque.ok_or(DecodeError::UnknownPaintTag {
                    offset: self.pos - 1,
                    tag,
                });
            }
            PAINT_SOLID => {
                self.need(4)?;
                let a = self.buf[self.pos + 3];
                self.pos += 4;
                a == 255
            }
            PAINT_GRADIENT => {
                self.need(5)?;
                let kind_tag = self.buf[self.pos];
                self.pos += 5;
                match kind_tag {
                    0 | 2 => self.skip(16)?,
                    1 => self.skip(24)?,
                    _ => {
                        return Err(DecodeError::UnknownPaintTag {
                            offset: self.pos - 5,
                            tag: kind_tag,
                        });
                    }
                }
                let stop_count = self.read_u16()? as usize;
                self.skip(stop_count.saturating_mul(21))?;
                false
            }
            PAINT_IMAGE => {
                self.skip(8)?;
                false
            }
            PAINT_PATTERN => {
                self.skip(16)?;
                let sub_len = self.read_u32()? as usize;
                self.skip(sub_len)?;
                false
            }
            _ => {
                return Err(DecodeError::UnknownPaintTag {
                    offset: self.pos - 1,
                    tag,
                });
            }
        };
        self.last_paint_opaque = Some(opaque);
        Ok(opaque)
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    #[inline]
    fn skip_path(&mut self) -> Result<(), DecodeError> {
        let prec = self.read_u8()?;
        let elem_bytes: usize = match prec {
            PATH_PREC_Q3 => 2,
            PATH_PREC_F32 => 4,
            PATH_PREC_RECT_Q3 => return self.skip(8),
            PATH_PREC_RECT_F32 => return self.skip(16),
            _ => {
                return Err(DecodeError::UnknownPathTag {
                    offset: self.pos - 1,
                    tag: prec,
                });
            }
        };
        loop {
            let tag = self.read_u8()?;
            match tag {
                PATH_MOVE | PATH_LINE => self.skip(elem_bytes * 2)?,
                PATH_QUAD => self.skip(elem_bytes * 4)?,
                PATH_CURVE => self.skip(elem_bytes * 6)?,
                PATH_CLOSE => {}
                PATH_END_TAG => return Ok(()),
                _ => {
                    return Err(DecodeError::UnknownPathTag {
                        offset: self.pos - 1,
                        tag,
                    });
                }
            }
        }
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    fn skip_layer_filter(&mut self) -> Result<(), DecodeError> {
        let count = self.read_u8()? as usize;
        for _ in 0..count {
            let kind_offset = self.pos;
            let kind = self.read_u8()?;
            match kind {
                FILTER_GAUSSIAN_BLUR => self.skip(5)?,
                FILTER_COLOR_MATRIX => self.skip(80)?,
                FILTER_DROP_SHADOW => self.skip(29)?,
                _ => {
                    return Err(DecodeError::UnknownOpTag {
                        offset: kind_offset,
                        tag: kind,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Result of the zero-allocation composition pre-scan.
#[derive(Default, Debug, PartialEq, Eq)]
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) struct CompositionScan {
    pub non_source_over: bool,
    pub clip_needs_layer: Vec<bool>,
    pub has_filter: bool,
    pub depth: u32,
    pub unbalanced: bool,
    pub opaque_background: bool,
}

/// Fast zero-allocation pre-scan for `scene_replay::scan_layer_composition`.
/// Skips geometry, paint stops, glyphs, and text runs without allocating.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) fn scan_composition_ops<F, C>(
    bytes: &[u8],
    mut on_opaque_bg_candidate: F,
    compose_is_non_source_over: C,
) -> (CompositionScan, Result<(), DecodeError>)
where
    F: FnMut(&[DecodedPathEl]) -> bool,
    C: Fn(u8) -> bool,
{
    let mut scan = CompositionScan::default();
    let res = (|| -> Result<(), DecodeError> {
        let header = parse_header(bytes)?;
        let op_stream_end = if header.resource_offset != 0 {
            header.resource_offset as usize
        } else {
            bytes.len()
        };
        if op_stream_end < HEADER_SIZE {
            return Err(DecodeError::UnexpectedEof {
                offset: op_stream_end,
                needed: HEADER_SIZE - op_stream_end,
            });
        }
        if op_stream_end > bytes.len() {
            return Err(DecodeError::UnexpectedEof {
                offset: bytes.len(),
                needed: op_stream_end - bytes.len(),
            });
        }
        let mut cur = Cursor {
            buf: &bytes[..op_stream_end],
            pos: HEADER_SIZE,
            last_transform: None,
            last_paint: None,
            last_paint_opaque: None,
        };
        let mut open_clips: Vec<Option<usize>> = Vec::new();
        let mut path_scratch: Vec<DecodedPathEl> = Vec::new();

        while cur.pos < cur.buf.len() {
            let tag = cur.read_u8()?;
            match tag {
                TAG_SCENE_META => {
                    cur.skip(4)?;
                }
                TAG_PUSH_LAYER => {
                    let blend = cur.read_u16()?;
                    cur.skip(4)?; // alpha
                    let _ = cur.read_transform()?;
                    cur.skip_path()?;
                    let compose = (blend >> 8) as u8;
                    if compose_is_non_source_over(compose) {
                        scan.non_source_over = true;
                        for index in open_clips.iter().flatten() {
                            scan.clip_needs_layer[*index] = true;
                        }
                    }
                    open_clips.push(None);
                    scan.depth += 1;
                }
                TAG_PUSH_CLIP_LAYER => {
                    let _ = cur.read_transform()?;
                    cur.skip_path()?;
                    open_clips.push(Some(scan.clip_needs_layer.len()));
                    scan.clip_needs_layer.push(false);
                    scan.depth += 1;
                }
                TAG_POP_LAYER => {
                    scan.unbalanced |= scan.depth == 0;
                    scan.depth = scan.depth.saturating_sub(1);
                    open_clips.pop();
                }
                TAG_PUSH_MASK_LAYER => {
                    let _ = cur.read_u8()?;
                    let _ = cur.read_transform()?;
                    cur.skip_path()?;
                    scan.non_source_over = true;
                    for index in open_clips.iter().flatten() {
                        scan.clip_needs_layer[*index] = true;
                    }
                    open_clips.push(None);
                    scan.depth += 1;
                }
                TAG_FILL => {
                    let _ = cur.read_u8()?;
                    let t = cur.read_transform()?;
                    cur.skip_brush_transform()?;
                    let is_opaque_solid = cur.skip_paint()?;
                    if !scan.opaque_background
                        && scan.depth == 0
                        && is_opaque_solid
                        && t.is_identity()
                    {
                        path_scratch.clear();
                        cur.read_path(&mut path_scratch)?;
                        if on_opaque_bg_candidate(&path_scratch) {
                            scan.opaque_background = true;
                        }
                    } else {
                        cur.skip_path()?;
                    }
                }
                TAG_STROKE => {
                    cur.skip(14)?; // width(4) + miter(4) + cap(1) + join(1) + dash_offset(4)
                    let dash_len = cur.read_u8()? as usize;
                    cur.skip(dash_len * 4)?;
                    let _ = cur.read_transform()?;
                    cur.skip_brush_transform()?;
                    let _ = cur.skip_paint()?;
                    cur.skip_path()?;
                }
                TAG_GLYPH_RUN | TAG_GLYPH_RUN_COMPACT => {
                    cur.skip(8)?; // font_id(4) + size(4)
                    let coord_len = cur.read_u16()? as usize;
                    cur.skip(coord_len * 2)?;
                    let _ = cur.read_transform()?;
                    let _ = cur.skip_paint()?;
                    let elem_bytes = if tag == TAG_GLYPH_RUN_COMPACT {
                        cur.skip(4)?; // baseline_y
                        6
                    } else {
                        12
                    };
                    let n = cur.read_u32()? as usize;
                    cur.skip(n.saturating_mul(elem_bytes))?;
                }
                TAG_BOX_SHADOW => {
                    let _ = cur.read_transform()?;
                    cur.skip(69)?;
                }
                TAG_ALIASED | TAG_RECT_CLIP => {}
                TAG_PART => {
                    let marker_offset = cur.pos;
                    match cur.read_u8()? {
                        1 => cur.skip(9)?,
                        0 => {}
                        marker => {
                            return Err(DecodeError::UnknownPartMarker {
                                offset: marker_offset,
                                marker,
                            });
                        }
                    }
                }
                TAG_GLYPH_TEXT => {
                    let text_offset = cur.pos;
                    let text_len = cur.read_u32()? as usize;
                    cur.need(text_len)?;
                    let text = std::str::from_utf8(&cur.buf[cur.pos..cur.pos + text_len]).map_err(
                        |_| DecodeError::InvalidGlyphText {
                            offset: text_offset,
                        },
                    )?;
                    cur.pos += text_len;
                    let n = cur.read_u32()? as usize;
                    cur.need(n.saturating_mul(GLYPH_TEXT_RANGE_BYTES))?;
                    for _ in 0..n {
                        let start = cur.read_u32()? as usize;
                        let end = cur.read_u32()? as usize;
                        if text.get(start..end).is_none() {
                            return Err(DecodeError::InvalidGlyphText {
                                offset: text_offset,
                            });
                        }
                    }
                }
                TAG_LAYER_FILTER | TAG_BACKDROP_FILTER => {
                    cur.skip_layer_filter()?;
                    scan.has_filter = true;
                }
                TAG_TEXT_RUN => {
                    cur.skip(8)?; // font_id(4) + size(4)
                    let coord_len = cur.read_u16()? as usize;
                    cur.skip(coord_len * 2)?;
                    let _ = cur.read_transform()?;
                    let _ = cur.skip_paint()?;
                    cur.skip(4)?; // start_x_q3 + start_y_q3
                    let text_len = cur.read_u16()? as usize;
                    cur.skip(text_len)?;
                    let kern_count = cur.read_u16()? as usize;
                    cur.skip(kern_count * 3 + 1)?;
                }
                _ => {
                    return Err(DecodeError::UnknownOpTag {
                        offset: cur.pos - 1,
                        tag,
                    });
                }
            }
        }
        Ok(())
    })();
    (scan, res)
}

#[inline(always)]
fn f32_le(bytes: &[u8]) -> f32 {
    f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}
#[inline(always)]
fn q3_le(bytes: &[u8]) -> f32 {
    i16::from_le_bytes([bytes[0], bytes[1]]) as f32 * Q3_PIXELS_PER_UNIT
}
#[inline(always)]
fn u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

type PatternMemo = (Arc<[u8]>, HashSet<u32>, HashSet<u64>);

#[derive(Debug, Default, Clone)]
pub struct StatsVisitor {
    pub push_layer: u32,
    pub push_clip_layer: u32,
    pub pop_layer: u32,
    pub fill: u32,
    pub stroke: u32,
    pub glyph_run: u32,
    pub box_shadow: u32,
    pub text_run: u32,
    pub text_char_total: u64,
    pub glyph_total: u64,
    pub distinct_font_ids: HashSet<u32>,
    pub distinct_image_hashes: HashSet<u64>,
    pub solid_paints: u32,
    pub gradient_paints: u32,
    pub image_paints: u32,
    pub gradient_stops: u64,
    pub max_layer_depth: u32,
    layer_depth: u32,
    pattern_depth: u8,
    pattern_memo: Option<PatternMemo>,
    pub bytes_by_tag: [u64; 16],
    pub count_by_tag: [u64; 16],
}

impl StatsVisitor {
    fn push(&mut self) {
        self.layer_depth += 1;
        if self.layer_depth > self.max_layer_depth {
            self.max_layer_depth = self.layer_depth;
        }
    }
    fn record_paint(&mut self, paint: &DecodedPaint) {
        match paint {
            DecodedPaint::Solid { .. } => self.solid_paints += 1,
            DecodedPaint::Gradient(g) => {
                self.gradient_paints += 1;
                self.gradient_stops += g.stops.len() as u64;
            }
            DecodedPaint::Image { content_hash } => {
                self.image_paints += 1;
                self.distinct_image_hashes.insert(*content_hash);
            }
            DecodedPaint::Pattern { ops, .. } => {
                if self.pattern_depth >= MAX_PATTERN_DEPTH {
                    return;
                }
                if let Some((memo_ops, fonts, images)) = &self.pattern_memo {
                    if Arc::ptr_eq(memo_ops, ops) {
                        self.distinct_font_ids.extend(fonts.iter().copied());
                        self.distinct_image_hashes.extend(images.iter().copied());
                        return;
                    }
                }
                let mut nested = StatsVisitor {
                    pattern_depth: self.pattern_depth + 1,
                    ..StatsVisitor::default()
                };
                let mut fonts = HashSet::new();
                let mut images = HashSet::new();
                if decode_sub_ops(ops, &mut nested).is_ok() {
                    fonts = nested.distinct_font_ids;
                    images = nested.distinct_image_hashes;
                }
                self.distinct_font_ids.extend(fonts.iter().copied());
                self.distinct_image_hashes.extend(images.iter().copied());
                self.pattern_memo = Some((Arc::clone(ops), fonts, images));
            }
        }
    }
}

impl SceneVisitor for StatsVisitor {
    fn on_push_layer(
        &mut self,
        _mix: u8,
        _compose: u8,
        _alpha: f32,
        _t: DecodedTransform,
        _clip: &[DecodedPathEl],
    ) {
        self.push_layer += 1;
        self.push();
    }
    fn on_push_clip_layer(&mut self, _t: DecodedTransform, _clip: &[DecodedPathEl]) {
        self.push_clip_layer += 1;
        self.push();
    }
    // The recorder counts a mask layer with the compositing layers.
    fn on_push_mask_layer(
        &mut self,
        _mode: DecodedMaskMode,
        _t: DecodedTransform,
        _clip: &[DecodedPathEl],
    ) {
        self.push_layer += 1;
        self.push();
    }
    fn on_pop_layer(&mut self) {
        self.pop_layer += 1;
        self.layer_depth = self.layer_depth.saturating_sub(1);
    }
    fn on_fill(
        &mut self,
        _rule: DecodedFillRule,
        _t: DecodedTransform,
        _bt: Option<DecodedTransform>,
        paint: DecodedPaint,
        _path: &[DecodedPathEl],
    ) {
        self.fill += 1;
        self.record_paint(&paint);
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "Preserves separate, ordered KSC0 Stroke fields in the visitor."
    )]
    fn on_stroke(
        &mut self,
        _w: f32,
        _m: f32,
        _c: DecodedCap,
        _j: DecodedJoin,
        _do: f32,
        _dashes: &[f32],
        _t: DecodedTransform,
        _bt: Option<DecodedTransform>,
        paint: DecodedPaint,
        _path: &[DecodedPathEl],
    ) {
        self.stroke += 1;
        self.record_paint(&paint);
    }
    fn on_glyph_run(
        &mut self,
        font_id: u32,
        _size: f32,
        _coords: &[i16],
        _t: DecodedTransform,
        paint: DecodedPaint,
        glyphs: &[(u32, f32, f32)],
    ) {
        self.glyph_run += 1;
        self.glyph_total += glyphs.len() as u64;
        self.distinct_font_ids.insert(font_id);
        self.record_paint(&paint);
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "Preserves separate, ordered KSC0 TextRun fields in the visitor."
    )]
    fn on_text_run(
        &mut self,
        font_id: u32,
        _size: f32,
        _coords: &[i16],
        _t: DecodedTransform,
        _rgba: (u8, u8, u8, u8),
        _sx: i16,
        _sy: i16,
        text: &[u8],
        _kerns: &[(u16, i8)],
        _flags: u8,
    ) {
        self.text_run += 1;
        self.distinct_font_ids.insert(font_id);
        self.text_char_total += bytecount_utf8_chars(text) as u64;
        self.solid_paints += 1;
    }
    fn on_box_shadow(&mut self, _t: DecodedTransform, _shadow: &DecodedBoxShadow) {
        self.box_shadow += 1;
    }
    fn on_op_bytes(&mut self, tag: u8, bytes: usize) {
        if tag == TAG_SCENE_META {
            return;
        }
        let i = (tag as usize) & 0x0f;
        self.bytes_by_tag[i] = self.bytes_by_tag[i].saturating_add(bytes as u64);
        self.count_by_tag[i] = self.count_by_tag[i].saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::scene_record::RecordingScene;
    use anyrender::{AntiAliasing, PaintScene as _, ScenePart as AnyScenePart};
    use kurbo::{Affine, Rect};
    use peniko::{Color, Fill};

    fn empty_frame_with_resource_offset(offset: u32) -> Vec<u8> {
        let mut bytes = vec![0; HEADER_SIZE];
        bytes[..4].copy_from_slice(&HEADER_MAGIC);
        bytes[4..8].copy_from_slice(&WIRE_VERSION.to_le_bytes());
        bytes[28..32].copy_from_slice(&offset.to_le_bytes());
        bytes
    }

    #[test]
    fn cursor_need_rejects_overflowing_end() {
        let cursor = Cursor {
            buf: &[],
            pos: usize::MAX,
            last_transform: None,
            last_paint: None,
            last_paint_opaque: None,
        };

        assert_eq!(
            cursor.need(1),
            Err(DecodeError::UnexpectedEof {
                offset: usize::MAX,
                needed: 1,
            }),
        );
    }

    #[test]
    fn decode_rejects_resource_offset_inside_header() {
        let offset = (HEADER_SIZE - 4) as u32;
        let bytes = empty_frame_with_resource_offset(offset);
        let expected = DecodeError::UnexpectedEof {
            offset: HEADER_SIZE - 4,
            needed: 4,
        };

        assert_eq!(
            decode(&bytes, &mut StatsVisitor::default()),
            Err(expected.clone())
        );
        let header = parse_header(&bytes).expect("header");
        let resource_error = match parse_resources(&bytes, &header) {
            Err(error) => error,
            Ok(_) => panic!("resource table inside the header was accepted"),
        };
        assert_eq!(resource_error, expected);
    }

    #[test]
    fn decode_rejects_resource_offset_past_frame() {
        let offset = HEADER_SIZE as u32 + 1;
        let bytes = empty_frame_with_resource_offset(offset);

        assert_eq!(
            decode(&bytes, &mut StatsVisitor::default()),
            Err(DecodeError::UnexpectedEof {
                offset: HEADER_SIZE,
                needed: 1,
            }),
        );
        let header = parse_header(&bytes).expect("header");
        let resource_error = match parse_resources(&bytes, &header) {
            Err(error) => error,
            Ok(_) => panic!("resource table past the frame was accepted"),
        };
        assert_eq!(
            resource_error,
            DecodeError::UnexpectedEof {
                offset: HEADER_SIZE + 1,
                needed: 4,
            },
        );
    }

    #[test]
    fn round_trip_scripted_scene() {
        let mut scene = RecordingScene::new();
        scene.set_viewport(800, 600, 0, 0);

        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(255, 0, 0, 255),
            None,
            &Rect::new(0.0, 0.0, 100.0, 50.0),
            AntiAliasing::Enabled,
        );
        scene.push_clip_layer(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            &Rect::new(10.0, 10.0, 90.0, 40.0),
        );
        scene.fill(
            Fill::EvenOdd,
            Affine::translate((5.0, 5.0)),
            Color::from_rgba8(0, 255, 0, 128),
            None,
            &Rect::new(20.0, 20.0, 80.0, 30.0),
            AntiAliasing::Enabled,
        );
        scene.stroke(
            &kurbo::Stroke::new(2.0),
            Affine::IDENTITY,
            Color::from_rgba8(0, 0, 255, 255),
            None,
            &Rect::new(30.0, 25.0, 70.0, 35.0),
            AntiAliasing::Enabled,
        );
        scene.pop_layer();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(0, 0, 0, 255),
            None,
            &Rect::new(0.0, 0.0, 100.0, 50.0),
            AntiAliasing::Enabled,
        );

        let stats_json = scene.stats_json();
        let framed = scene.finish_framed();

        let mut vis = StatsVisitor::default();
        let header = decode(&framed, &mut vis).expect("decode framed scene");
        assert_eq!(header.version, WIRE_VERSION);
        assert_eq!(header.viewport_w, 800);
        assert_eq!(header.viewport_h, 600);

        let want_fill = extract_number(&stats_json, "\"fill\":");
        let want_stroke = extract_number(&stats_json, "\"stroke\":");
        let want_push_clip = extract_number(&stats_json, "\"pushClipLayer\":");
        let want_pop = extract_number(&stats_json, "\"popLayer\":");
        let want_ops = extract_number(&stats_json, "\"opCount\":");

        assert_eq!(vis.fill as u64, want_fill);
        assert_eq!(vis.stroke as u64, want_stroke);
        assert_eq!(vis.push_clip_layer as u64, want_push_clip);
        assert_eq!(vis.pop_layer as u64, want_pop);
        let total_ops = (vis.push_layer
            + vis.push_clip_layer
            + vis.pop_layer
            + vis.fill
            + vis.stroke
            + vis.glyph_run
            + vis.box_shadow) as u64;
        assert_eq!(total_ops, want_ops);
    }

    #[test]
    fn part_markers_round_trip_without_counting_as_ops() {
        #[derive(Default)]
        struct Parts {
            seen: Vec<(u64, ScenePart)>,
            ends: usize,
        }
        impl SceneVisitor for Parts {
            fn on_part_begin(&mut self, node_id: u64, part: ScenePart) {
                self.seen.push((node_id, part));
            }
            fn on_part_end(&mut self) {
                self.ends += 1;
            }
            fn on_push_layer(
                &mut self,
                _mix: u8,
                _compose: u8,
                _alpha: f32,
                _t: DecodedTransform,
                _clip: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _t: DecodedTransform, _clip: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _rule: DecodedFillRule,
                _t: DecodedTransform,
                _bt: Option<DecodedTransform>,
                _paint: DecodedPaint,
                _path: &[DecodedPathEl],
            ) {
            }
            #[allow(
                clippy::too_many_arguments,
                reason = "Matches the KSC0 Stroke visitor payload."
            )]
            fn on_stroke(
                &mut self,
                _width: f32,
                _miter: f32,
                _cap: DecodedCap,
                _join: DecodedJoin,
                _dash_offset: f32,
                _dashes: &[f32],
                _t: DecodedTransform,
                _bt: Option<DecodedTransform>,
                _paint: DecodedPaint,
                _path: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _font_id: u32,
                _size: f32,
                _coords: &[i16],
                _t: DecodedTransform,
                _paint: DecodedPaint,
                _glyphs: &[(u32, f32, f32)],
            ) {
            }
        }

        let mut scene = RecordingScene::new();
        scene.set_viewport(200, 100, 0, 0);
        let rect = Rect::new(0.0, 0.0, 10.0, 10.0);
        let node_id = (1u64 << 32) | 7;
        for part in [
            AnyScenePart::Background,
            AnyScenePart::TextDecoration,
            AnyScenePart::Checkbox { checked: true },
            AnyScenePart::Radio { checked: false },
        ] {
            scene.begin_part(node_id, part);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(0, 0, 0, 255),
                None,
                &rect,
                AntiAliasing::Enabled,
            );
            scene.end_part();
        }
        let stats_json = scene.stats_json();
        let framed = scene.finish_framed();

        let mut parts = Parts::default();
        decode(&framed, &mut parts).expect("decode framed scene");
        assert_eq!(
            parts.seen,
            vec![
                (node_id, ScenePart::Background),
                (node_id, ScenePart::TextDecoration),
                (node_id, ScenePart::Checkbox { checked: true }),
                (node_id, ScenePart::Radio { checked: false }),
            ]
        );
        assert_eq!(parts.ends, 4);

        assert_eq!(extract_number(&stats_json, "\"opCount\":"), 4);
    }

    #[test]
    fn replay_scenes_omit_part_markers() {
        let mut scene = RecordingScene::for_replay();
        scene.begin_part(7, AnyScenePart::Background);
        scene.end_part();
        assert_eq!(scene.finish_framed().len(), HEADER_SIZE);
    }

    #[test]
    fn decoder_rejects_unknown_part_marker() {
        let mut scene = RecordingScene::new();
        scene.begin_part(7, AnyScenePart::Background);
        let mut framed = scene.finish_framed();
        framed[HEADER_SIZE + 1] = 2;

        let err = decode(&framed, &mut StatsVisitor::default()).unwrap_err();
        assert_eq!(
            err,
            DecodeError::UnknownPartMarker {
                offset: HEADER_SIZE + 1,
                marker: 2,
            }
        );
    }

    #[test]
    fn header_rejects_bad_magic() {
        let mut bad = vec![0u8; HEADER_SIZE];
        bad[0..4].copy_from_slice(b"XXXX");
        let err = parse_header(&bad).unwrap_err();
        assert!(matches!(err, DecodeError::BadMagic { .. }));
    }

    #[test]
    fn header_rejects_short_buffer() {
        let err = parse_header(b"KSC0").unwrap_err();
        assert!(matches!(err, DecodeError::ShortHeader { got: 4 }));
    }

    #[test]
    fn header_rejects_wrong_version() {
        let mut buf = vec![0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(&HEADER_MAGIC);
        buf[4..8].copy_from_slice(&99u32.to_le_bytes());
        let err = parse_header(&buf).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::UnsupportedVersion { got: 99, .. }
        ));
    }

    #[test]
    fn round_trip_image_resource() {
        use peniko::{Blob, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
        let rgba: Vec<u8> = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 0, 0, 0, 0];
        let data = ImageData {
            data: Blob::new(std::sync::Arc::new(rgba.clone())),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 2,
            height: 2,
        };
        let brush = ImageBrush::new(data);

        let mut scene = RecordingScene::new();
        scene.set_viewport(100, 100, 0, 0);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, 50.0, 50.0),
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();

        let header = parse_header(&framed).expect("header");
        assert!(header.resource_offset != 0, "resource_offset should be set");

        let resources = parse_resources(&framed, &header).expect("parse resources");
        assert_eq!(resources.by_hash.len(), 1);
        let entry = resources.by_hash.values().next().unwrap();
        assert_eq!(entry.width, 2);
        assert_eq!(entry.height, 2);
        assert_eq!(entry.format, 0);
        assert_eq!(entry.kind, ResourceKind::Image);
        assert_eq!(entry.data, rgba);
    }

    #[test]
    fn round_trip_gradient_linear_srgb() {
        use peniko::color::{ColorSpaceTag, DynamicColor, Flags, HueDirection};
        use peniko::{
            ColorStop, ColorStops, Extend, Gradient, GradientKind, InterpolationAlphaSpace,
            LinearGradientPosition,
        };
        let stops = ColorStops(smallvec::smallvec![
            ColorStop {
                offset: 0.0,
                color: DynamicColor {
                    cs: ColorSpaceTag::Srgb,
                    flags: Flags::default(),
                    components: [1.0, 0.0, 0.0, 1.0],
                },
            },
            ColorStop {
                offset: 0.5,
                color: DynamicColor {
                    cs: ColorSpaceTag::Srgb,
                    flags: Flags::default(),
                    components: [0.0, 1.0, 0.0, 0.5],
                },
            },
            ColorStop {
                offset: 1.0,
                color: DynamicColor {
                    cs: ColorSpaceTag::Oklab,
                    flags: Flags::default(),
                    components: [0.0, 0.0, 1.0, 1.0],
                },
            },
        ]);
        let gradient = Gradient {
            kind: GradientKind::Linear(LinearGradientPosition {
                start: Point::new(10.0, 20.0),
                end: Point::new(110.0, 220.0),
            }),
            extend: Extend::Reflect,
            interpolation_cs: ColorSpaceTag::Oklab,
            hue_direction: HueDirection::Longer,
            interpolation_alpha_space: InterpolationAlphaSpace::Unpremultiplied,
            stops,
        };

        let mut scene = RecordingScene::new();
        scene.set_viewport(200, 200, 0, 0);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &gradient,
            None,
            &Rect::new(0.0, 0.0, 100.0, 100.0),
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();

        #[derive(Default)]
        struct CapturePaint {
            seen: Option<DecodedPaint>,
        }
        impl SceneVisitor for CapturePaint {
            fn on_push_layer(
                &mut self,
                _: u8,
                _: u8,
                _: f32,
                _: DecodedTransform,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _: DecodedTransform, _: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _: DecodedFillRule,
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                p: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
                self.seen = Some(p);
            }
            #[allow(
                clippy::too_many_arguments,
                reason = "Matches the KSC0 Stroke visitor payload."
            )]
            fn on_stroke(
                &mut self,
                _: f32,
                _: f32,
                _: DecodedCap,
                _: DecodedJoin,
                _: f32,
                _: &[f32],
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _: u32,
                _: f32,
                _: &[i16],
                _: DecodedTransform,
                _: DecodedPaint,
                _: &[(u32, f32, f32)],
            ) {
            }
        }
        let mut cap = CapturePaint::default();
        decode(&framed, &mut cap).expect("decode");
        let paint = cap.seen.expect("paint captured");
        let dg = match paint {
            DecodedPaint::Gradient(g) => g,
            other => panic!("expected gradient, got {:?}", other),
        };

        assert_eq!(dg.extend, Extend::Reflect as u8);
        assert_eq!(dg.interpolation_cs, ColorSpaceTag::Oklab as u8);
        assert_eq!(dg.hue_direction, HueDirection::Longer as u8);
        assert_eq!(
            dg.interpolation_alpha_space,
            InterpolationAlphaSpace::Unpremultiplied as u8
        );
        match dg.kind {
            DecodedGradientKind::Linear { start, end } => {
                assert_eq!(start, (10.0, 20.0));
                assert_eq!(end, (110.0, 220.0));
            }
            other => panic!("expected linear, got {:?}", other),
        }
        assert_eq!(dg.stops.len(), 3);
        assert_eq!(dg.stops[0].offset, 0.0);
        assert_eq!(dg.stops[0].cs, ColorSpaceTag::Srgb as u8);
        assert_eq!(dg.stops[0].components, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(dg.stops[1].offset, 0.5);
        assert_eq!(dg.stops[1].components, [0.0, 1.0, 0.0, 0.5]);
        assert_eq!(dg.stops[2].cs, ColorSpaceTag::Oklab as u8);
        assert_eq!(dg.stops[2].components, [0.0, 0.0, 1.0, 1.0]);

        let rebuilt = dg.to_peniko_gradient();
        assert!(matches!(rebuilt.kind, GradientKind::Linear(_)));
        assert_eq!(rebuilt.stops.0.len(), 3);
    }

    #[test]
    fn round_trip_gradient_brush_transform_survives() {
        use peniko::color::{ColorSpaceTag, DynamicColor, Flags, HueDirection};
        use peniko::{
            ColorStop, ColorStops, Extend, Gradient, GradientKind, InterpolationAlphaSpace,
            SweepGradientPosition,
        };
        let stops = ColorStops(smallvec::smallvec![
            ColorStop {
                offset: 0.0,
                color: DynamicColor {
                    cs: ColorSpaceTag::Srgb,
                    flags: Flags::default(),
                    components: [188.0 / 255.0, 193.0 / 255.0, 205.0 / 255.0, 1.0],
                },
            },
            ColorStop {
                offset: 1.0,
                color: DynamicColor {
                    cs: ColorSpaceTag::Srgb,
                    flags: Flags::default(),
                    components: [1.0, 1.0, 1.0, 1.0],
                },
            },
        ]);
        let gradient = Gradient {
            kind: GradientKind::Sweep(SweepGradientPosition {
                center: Point::new(0.0, 0.0),
                start_angle: 0.0,
                end_angle: std::f32::consts::PI * 2.0,
            }),
            extend: Extend::Pad,
            interpolation_cs: ColorSpaceTag::Srgb,
            hue_direction: HueDirection::Shorter,
            interpolation_alpha_space: InterpolationAlphaSpace::Premultiplied,
            stops,
        };

        let brush_xform = Affine::rotate(0.0).then_translate(kurbo::Vec2::new(-100.0, 800.0));

        let mut scene = RecordingScene::new();
        scene.set_viewport(1000, 800, 0, 0);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &gradient,
            Some(brush_xform),
            &Rect::new(0.0, 0.0, 1000.0, 800.0),
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();

        #[derive(Default)]
        struct CaptureBt {
            seen: Option<Option<DecodedTransform>>,
        }
        impl SceneVisitor for CaptureBt {
            fn on_push_layer(
                &mut self,
                _: u8,
                _: u8,
                _: f32,
                _: DecodedTransform,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _: DecodedTransform, _: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _: DecodedFillRule,
                _: DecodedTransform,
                bt: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
                self.seen = Some(bt);
            }
            #[allow(
                clippy::too_many_arguments,
                reason = "Matches the KSC0 Stroke visitor payload."
            )]
            fn on_stroke(
                &mut self,
                _: f32,
                _: f32,
                _: DecodedCap,
                _: DecodedJoin,
                _: f32,
                _: &[f32],
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _: u32,
                _: f32,
                _: &[i16],
                _: DecodedTransform,
                _: DecodedPaint,
                _: &[(u32, f32, f32)],
            ) {
            }
        }
        let mut cap = CaptureBt::default();
        decode(&framed, &mut cap).expect("decode");
        let bt = cap
            .seen
            .expect("fill visited")
            .expect("brush_transform present");
        let src_c = brush_xform.as_coeffs();
        for (i, slot) in bt.0.iter().enumerate() {
            assert_eq!(*slot, src_c[i] as f32, "coeff {i} mismatch");
        }
    }

    #[test]
    fn round_trip_solid_fill_encodes_none_brush_transform() {
        let mut scene = RecordingScene::new();
        scene.set_viewport(50, 50, 0, 0);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(0, 0, 0, 255),
            None,
            &Rect::new(0.0, 0.0, 10.0, 10.0),
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();

        #[derive(Default)]
        struct Chk {
            bt_was_none: bool,
            visited: bool,
        }
        impl SceneVisitor for Chk {
            fn on_push_layer(
                &mut self,
                _: u8,
                _: u8,
                _: f32,
                _: DecodedTransform,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _: DecodedTransform, _: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _: DecodedFillRule,
                _: DecodedTransform,
                bt: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
                self.visited = true;
                self.bt_was_none = bt.is_none();
            }
            #[allow(
                clippy::too_many_arguments,
                reason = "Matches the KSC0 Stroke visitor payload."
            )]
            fn on_stroke(
                &mut self,
                _: f32,
                _: f32,
                _: DecodedCap,
                _: DecodedJoin,
                _: f32,
                _: &[f32],
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _: u32,
                _: f32,
                _: &[i16],
                _: DecodedTransform,
                _: DecodedPaint,
                _: &[(u32, f32, f32)],
            ) {
            }
        }
        let mut chk = Chk::default();
        decode(&framed, &mut chk).expect("decode");
        assert!(chk.visited);
        assert!(chk.bt_was_none);
    }

    #[test]
    fn round_trip_no_resources_leaves_offset_zero() {
        let mut scene = RecordingScene::new();
        scene.set_viewport(50, 50, 0, 0);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(0, 0, 0, 255),
            None,
            &Rect::new(0.0, 0.0, 10.0, 10.0),
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();
        let header = parse_header(&framed).expect("header");
        assert_eq!(header.resource_offset, 0);
        let mut vis = StatsVisitor::default();
        decode(&framed, &mut vis).expect("decode");
        assert_eq!(vis.fill, 1);
    }

    #[test]
    fn round_trip_f32_path_preserves_large_coordinates() {
        let mut path = kurbo::BezPath::new();
        path.move_to((10.0, 6000.5));
        path.line_to((-5000.25, 6010.0));
        path.quad_to((1.0, 6001.5), (2.5, 6002.25));
        path.curve_to((3.0, 6003.0), (4.0, 6004.0), (5.0, 6005.0));
        path.close_path();

        let mut scene = RecordingScene::new();
        scene.set_viewport(100, 100, 0, 0);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(1, 2, 3, 255),
            None,
            &path,
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();

        #[derive(Default)]
        struct CapturePath(Vec<DecodedPathEl>);
        impl SceneVisitor for CapturePath {
            fn on_push_layer(
                &mut self,
                _: u8,
                _: u8,
                _: f32,
                _: DecodedTransform,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _: DecodedTransform, _: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _: DecodedFillRule,
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                path: &[DecodedPathEl],
            ) {
                self.0.extend_from_slice(path);
            }
            #[allow(
                clippy::too_many_arguments,
                reason = "Matches the KSC0 Stroke visitor payload."
            )]
            fn on_stroke(
                &mut self,
                _: f32,
                _: f32,
                _: DecodedCap,
                _: DecodedJoin,
                _: f32,
                _: &[f32],
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _: u32,
                _: f32,
                _: &[i16],
                _: DecodedTransform,
                _: DecodedPaint,
                _: &[(u32, f32, f32)],
            ) {
            }
        }
        let mut cap = CapturePath::default();
        decode(&framed, &mut cap).expect("decode f32 path");
        assert_eq!(
            cap.0,
            vec![
                DecodedPathEl::Move { x: 10.0, y: 6000.5 },
                DecodedPathEl::Line {
                    x: -5000.25,
                    y: 6010.0,
                },
                DecodedPathEl::Quad {
                    cx: 1.0,
                    cy: 6001.5,
                    x: 2.5,
                    y: 6002.25,
                },
                DecodedPathEl::Curve {
                    c1x: 3.0,
                    c1y: 6003.0,
                    c2x: 4.0,
                    c2y: 6004.0,
                    x: 5.0,
                    y: 6005.0,
                },
                DecodedPathEl::Close,
            ]
        );
    }

    fn frame_with_ops(ops: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER_SIZE];
        bytes[..4].copy_from_slice(&HEADER_MAGIC);
        bytes[4..8].copy_from_slice(&WIRE_VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&100u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&100u32.to_le_bytes());
        bytes.extend_from_slice(ops);
        bytes
    }

    fn push_fill_prefix(out: &mut Vec<u8>) {
        out.push(TAG_FILL);
        out.push(0);
        out.push(TXFORM_IDENTITY);
        out.push(0);
    }

    fn push_rect_path(out: &mut Vec<u8>, rect: [f32; 4]) {
        out.push(PATH_PREC_RECT_F32);
        for v in rect {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn push_linear_gradient(out: &mut Vec<u8>, stops: usize) {
        out.push(PAINT_GRADIENT);
        out.extend_from_slice(&[0u8; 5]);
        for v in [0.0f32, 0.0, 10.0, 0.0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(stops as u16).to_le_bytes());
        for i in 0..stops {
            out.extend_from_slice(&(i as f32).to_le_bytes());
            out.push(0);
            for c in [1.0f32, 0.0, 0.0, 1.0] {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
    }

    #[test]
    fn repeated_gradient_paints_decode_without_a_scene_stop_cap() {
        let mut ops = Vec::new();
        for i in 0..65 {
            push_fill_prefix(&mut ops);
            if i == 0 {
                push_linear_gradient(&mut ops, 1024);
            } else {
                ops.push(PAINT_SAME_AS_PREV);
            }
            push_rect_path(&mut ops, [0.0, 0.0, 10.0, 10.0]);
        }
        let framed = frame_with_ops(&ops);
        decode(&framed, &mut StatsVisitor::default())
            .expect("repeated gradient paints share one decoded payload");

        let mut ops = Vec::new();
        push_fill_prefix(&mut ops);
        push_linear_gradient(&mut ops, 1025);
        push_rect_path(&mut ops, [0.0, 0.0, 10.0, 10.0]);
        let framed = frame_with_ops(&ops);
        decode(&framed, &mut StatsVisitor::default())
            .expect("single gradients use the full wire stop count");
    }

    #[test]
    fn repeated_pattern_fills_share_decoded_ops() {
        let sub_len = 64 * 1024;
        let fills = 2000usize;
        let mut ops = Vec::new();
        let mut expected_hash = 0u64;
        for i in 0..fills {
            push_fill_prefix(&mut ops);
            if i == 0 {
                ops.push(PAINT_PATTERN);
                for v in [0.0f32, 0.0, 8.0, 8.0] {
                    ops.extend_from_slice(&v.to_le_bytes());
                }
                ops.extend_from_slice(&(sub_len as u32).to_le_bytes());
                let start = ops.len();
                ops.resize(start + sub_len, 0u8);
                expected_hash = fx_hash_u64(&ops[start..start + sub_len]);
            } else {
                ops.push(PAINT_SAME_AS_PREV);
            }
            push_rect_path(&mut ops, [0.0, 0.0, 16.0, 16.0]);
        }
        let framed = frame_with_ops(&ops);

        struct Capture {
            first: Option<Arc<[u8]>>,
            expected_hash: u64,
            count: usize,
            shared: bool,
            hash_ok: bool,
            tile_ok: bool,
        }
        impl SceneVisitor for Capture {
            fn on_push_layer(
                &mut self,
                _: u8,
                _: u8,
                _: f32,
                _: DecodedTransform,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _: DecodedTransform, _: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _: DecodedFillRule,
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                paint: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
                let DecodedPaint::Pattern {
                    tile,
                    ops,
                    ops_hash,
                } = paint
                else {
                    return;
                };
                self.count += 1;
                self.tile_ok &= tile == [0.0, 0.0, 8.0, 8.0];
                self.tile_ok &= ops.len() == 64 * 1024;
                if let Some(first) = &self.first {
                    self.shared &= Arc::ptr_eq(first, &ops);
                    self.shared &= Arc::strong_count(&ops) <= 3;
                } else {
                    self.hash_ok = ops_hash == self.expected_hash;
                    self.first = Some(ops);
                }
            }
            #[allow(
                clippy::too_many_arguments,
                reason = "Matches the KSC0 Stroke visitor payload."
            )]
            fn on_stroke(
                &mut self,
                _: f32,
                _: f32,
                _: DecodedCap,
                _: DecodedJoin,
                _: f32,
                _: &[f32],
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _: u32,
                _: f32,
                _: &[i16],
                _: DecodedTransform,
                _: DecodedPaint,
                _: &[(u32, f32, f32)],
            ) {
            }
        }
        let mut cap = Capture {
            first: None,
            expected_hash,
            count: 0,
            shared: true,
            hash_ok: false,
            tile_ok: true,
        };
        decode(&framed, &mut cap).expect("decode");
        assert_eq!(cap.count, fills);
        assert!(cap.tile_ok);
        assert!(cap.hash_ok, "pattern ops_hash must match fx_hash_u64");
        assert!(cap.shared, "SAME_AS_PREV pattern fills must share one Arc");
    }

    #[test]
    fn stats_visitor_merges_pattern_resources_without_counts() {
        let mut sub_ops = Vec::new();
        push_fill_prefix(&mut sub_ops);
        sub_ops.push(PAINT_IMAGE);
        sub_ops.extend_from_slice(&7u64.to_le_bytes());
        push_rect_path(&mut sub_ops, [0.0, 0.0, 8.0, 8.0]);
        sub_ops.push(TAG_GLYPH_RUN);
        sub_ops.extend_from_slice(&5u32.to_le_bytes());
        sub_ops.extend_from_slice(&12.0f32.to_le_bytes());
        sub_ops.extend_from_slice(&0u16.to_le_bytes());
        sub_ops.push(TXFORM_IDENTITY);
        sub_ops.push(PAINT_SOLID);
        sub_ops.extend_from_slice(&[255, 0, 0, 255]);
        sub_ops.extend_from_slice(&1u32.to_le_bytes());
        sub_ops.extend_from_slice(&36u32.to_le_bytes());
        sub_ops.extend_from_slice(&0.0f32.to_le_bytes());
        sub_ops.extend_from_slice(&0.0f32.to_le_bytes());

        let mut ops = Vec::new();
        push_fill_prefix(&mut ops);
        ops.push(PAINT_PATTERN);
        for v in [0.0f32, 0.0, 8.0, 8.0] {
            ops.extend_from_slice(&v.to_le_bytes());
        }
        ops.extend_from_slice(&(sub_ops.len() as u32).to_le_bytes());
        ops.extend_from_slice(&sub_ops);
        push_rect_path(&mut ops, [0.0, 0.0, 16.0, 16.0]);
        let framed = frame_with_ops(&ops);

        let mut vis = StatsVisitor::default();
        decode(&framed, &mut vis).expect("decode");
        assert_eq!(
            vis.fill, 1,
            "nested fills must not merge into top-level counts"
        );
        assert_eq!(vis.glyph_run, 0);
        assert_eq!(vis.image_paints, 0);
        assert!(vis.distinct_image_hashes.contains(&7));
        assert!(vis.distinct_font_ids.contains(&5));
    }

    fn extract_number(json: &str, key: &str) -> u64 {
        let start = json.find(key).expect("key present") + key.len();
        let tail = &json[start..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        tail[..end].parse().expect("number parses")
    }
}
