// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Element geometry: viewport, bounding, inline-aware, and intersection rects, and offset
//! metrics.

use blitz_dom::CopyStyleGetters as _;
use std::collections::HashSet;
use std::panic;

use blitz_dom::node::{SpecialElementData, TextBrush, TextLayout};
use blitz_dom::{local_name, ns, util::Point, BaseDocument, Node, NodeData};
use blitz_html::HtmlDocument;
use blitz_traits::NodeId;
use parley::{Affinity, Cursor};
use serde::Serialize;
use taffy::{Position, ResolveOrZero};
use wasm_bindgen::prelude::*;

use crate::{emulated_color_scheme, DomHandle, LayoutMode};
use crate::dom::tree::{generates_box, has_layout_data};
use crate::layout::scroll::{is_scroll_container, overflow_clips};

pub(crate) fn svg_natural_dimensions(
    width: Option<f32>,
    height: Option<f32>,
    aspect: Option<f32>,
) -> (f32, f32) {
    match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => match aspect {
            Some(r) => (w, w / r),
            None => (w, 150.0),
        },
        (None, Some(h)) => match aspect {
            Some(r) => (h * r, h),
            None => (300.0, h),
        },
        (None, None) => match aspect {
            Some(r) if r >= 2.0 => (300.0, 300.0 / r),
            Some(r) => (150.0 * r, 150.0),
            None => (300.0, 150.0),
        },
    }
}

// The TypeScript shape of a serialized Rect (getBoundingClientRect).
#[wasm_bindgen(typescript_custom_section)]
const TS_RECT: &str = r#"
export interface KsLayoutRect {
    x: number;
    y: number;
    width: number;
    height: number;
    hasBox?: boolean;
}
"#;

pub(crate) struct Rect {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) has_box: Option<bool>,
}

#[derive(Serialize)]
struct GeometryRect {
    x: f32,
    y: f32,
    top: f32,
    left: f32,
    right: f32,
    bottom: f32,
    width: f32,
    height: f32,
}

impl GeometryRect {
    const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        top: 0.0,
        left: 0.0,
        right: 0.0,
        bottom: 0.0,
        width: 0.0,
        height: 0.0,
    };

    fn from_rect(rect: &Rect, scroll_x: f32, scroll_y: f32) -> Self {
        Self::from_edges(
            rect.x - scroll_x,
            rect.y - scroll_y,
            rect.x - scroll_x + rect.width,
            rect.y - scroll_y + rect.height,
        )
    }

    fn from_edges(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            x: left,
            y: top,
            top,
            left,
            right,
            bottom,
            width: right - left,
            height: bottom - top,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IntersectionGeometry {
    target: GeometryRect,
    root_bounds: Option<GeometryRect>,
    intersection_rect: GeometryRect,
    is_intersecting: bool,
    intersection_ratio: f32,
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(object_literal)]
    fn js_layout_rect(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        #[wasm_bindgen(js_name = "hasBox", skip_if_undefined)] has_box: Option<bool>,
    ) -> JsValue;

    #[wasm_bindgen(object_literal)]
    fn js_offset_metrics(parent: f64, top: f64, left: f64, width: f64, height: f64) -> JsValue;
}

impl Rect {
    const ZERO: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
        has_box: None,
    };

    pub(crate) const fn resolved(x: f32, y: f32, width: f32, height: f32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
            has_box: Some(true),
        }
    }

    fn to_js(&self) -> JsValue {
        js_layout_rect(self.x, self.y, self.width, self.height, self.has_box)
    }
}

pub(crate) fn composed_transform_for_node(
    doc: &BaseDocument,
    node_id: NodeId,
) -> Option<(kurbo::Affine, f64)> {
    let scale = doc.viewport().scale_f64();
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }

    let mut chain = Vec::new();
    let mut has_transform = false;
    let mut current = Some(node_id);
    for _ in 0..4096 {
        let Some(id) = current else { break };
        let node = doc.get_node(id)?;
        chain.push(id);
        if node.transform().is_some() {
            has_transform = true;
        }
        current = node.containing_block();
    }
    if current.is_some() || !has_transform {
        return None;
    }
    chain.reverse();

    let mut composed = kurbo::Affine::IDENTITY;
    for &id in &chain {
        let node = doc.get_node(id)?;
        let parent = node
            .containing_block()
            .and_then(|parent| doc.get_node(parent));
        let (mut parent_scroll_x, mut parent_scroll_y) = parent
            .map(|parent| (parent.scroll_offset().x, parent.scroll_offset().y))
            .unwrap_or((0.0, 0.0));
        // A viewport-fixed box cancels the scroll (see fixed_scroll_anchor).
        if node.taffy_position() == Position::Fixed
            && parent.is_some_and(|parent| parent.id() == doc.root_element().id())
        {
            let viewport_scroll = doc.tree().fixed_anchor_scroll();
            parent_scroll_x = -viewport_scroll.x;
            parent_scroll_y = -viewport_scroll.y;
        }
        composed *= kurbo::Affine::translate((
            (node.final_layout().location.x as f64 - parent_scroll_x) * scale,
            (node.final_layout().location.y as f64 - parent_scroll_y) * scale,
        ));
        if let Some(transform) = node.transform() {
            composed *= transform;
        }
    }

    Some((composed, scale))
}

fn rect_edges(rect: &Rect) -> [f32; 4] {
    [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height]
}

fn intersect_edges(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let out = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (out[0] <= out[2] && out[1] <= out[3]).then_some(out)
}

fn resolve_margins(margins: &[f32], width: f32, height: f32) -> [f32; 4] {
    std::array::from_fn(|side| {
        let value = margins.get(side * 2).copied().unwrap_or(0.0);
        if margins.get(side * 2 + 1).copied().unwrap_or(0.0) == 0.0 {
            value
        } else {
            value * if side % 2 == 0 { height } else { width } / 100.0
        }
    })
}

fn padding_edges(node: &Node, [l, t, r, b]: [f32; 4]) -> [f32; 4] {
    let border = node.final_layout().border;
    let (left, top) = (l + border.left, t + border.top);
    [
        left,
        top,
        (r - border.right).max(left),
        (b - border.bottom).max(top),
    ]
}

/// Whether `style` makes its element the containing block of `position: fixed` descendants,
/// whatever its own `position`: a transform, perspective, filter, `contain: layout | paint`, or
/// the matching `will-change` value.
/// <https://www.w3.org/TR/css-position-3/#fixed-cb>
fn establishes_fixed_containing_block(style: &::style::properties::ComputedValues) -> bool {
    use style::values::computed::{Perspective, Rotate, Scale, Translate};
    use style::values::specified::box_::{Contain, WillChangeBits};

    let box_style = style.get_box();
    let transformed = !box_style.transform.0.is_empty()
        || !matches!(box_style.translate, Translate::None)
        || !matches!(box_style.rotate, Rotate::None)
        || !matches!(box_style.scale, Scale::None)
        || !matches!(box_style.perspective, Perspective::None);
    let will_change = box_style.will_change.bits.intersects(
        WillChangeBits::TRANSFORM
            | WillChangeBits::PERSPECTIVE
            | WillChangeBits::FIXPOS_CB_NON_SVG
            | WillChangeBits::CONTAIN,
    );
    let contained = box_style
        .contain
        .intersects(Contain::LAYOUT | Contain::PAINT);
    let effects = style.get_effects();

    transformed
        || will_change
        || contained
        || !effects.filter.0.is_empty()
        || !effects.backdrop_filter.0.is_empty()
}

/// The flat-tree parent: the assigned slot of a slotted node, the host of a shadow root, else
/// the DOM parent. A slot that left the node's shadow root is stale and is not followed.
fn flat_tree_parent(doc: &BaseDocument, node: &Node) -> Option<NodeId> {
    let assigned_slot = node.assigned_slot().filter(|&slot_id| {
        doc.get_node(slot_id)
            .and_then(|slot| slot.containing_shadow_root_id())
            .and_then(|root_id| doc.get_node(root_id))
            .and_then(|root| root.shadow_root_data().map(|data| data.host))
            == node.parent_id()
    });
    assigned_slot
        .or_else(|| node.shadow_root_data().map(|root| root.host))
        .or_else(|| node.parent_id())
}

fn containing_block_of(doc: &HtmlDocument, node: &Node) -> Option<NodeId> {
    use style::properties::generated::longhands::position::computed_value::T as Position;
    use style::values::specified::box_::DisplayOutside;
    let position = node
        .primary_styles()
        .map_or(Position::Static, |s| *s.get_box().get_position());
    // Follow the flat tree: a shadow root's content must reach the host's
    // ancestors, or an ancestor root never appears in the chain.
    let mut current = flat_tree_parent(doc.as_ref(), node);
    for _ in 0..4096 {
        let Some(id) = current else { break };
        // A stale flat-tree edge must never name the walk's own start.
        if id == node.id() {
            break;
        }
        let parent = doc.get_node(id)?;
        if let Some(styles) = parent.primary_styles().filter(|_| parent.is_element()) {
            let establishes = match position {
                Position::Fixed => establishes_fixed_containing_block(&styles),
                // Out-of-flow boxes are also contained by a transform, filter or `contain`,
                // which is how a `will-change: transform` scroll container clips them.
                Position::Absolute => {
                    *styles.get_box().get_position() != Position::Static
                        || establishes_fixed_containing_block(&styles)
                }
                _ => styles.clone_display().outside() != DisplayOutside::None,
            };
            if establishes {
                return Some(id);
            }
        }
        current = flat_tree_parent(doc.as_ref(), parent);
    }
    None
}

fn clip_to_containing_blocks(
    doc: &HtmlDocument,
    target: &Node,
    root: Option<NodeId>,
    scroll_margin: &[f32],
    mut rect: [f32; 4],
) -> Option<[f32; 4]> {
    let root_element = doc.root_element();
    let body_propagates = overflow_clips(root_element) == (false, false);
    // An SVG `clip-path="url(#id)"` on an ancestor `<g>`/`<svg>` is not a CSS basic shape, so
    // the containing-block walk below cannot see it. The clipped canvas box already applies
    // every SVG ancestor clip; a target clipped away intersects nothing.
    if is_svg_canvas_descendant(target) {
        let clipped = svg_descendant_rect_for_node(doc.as_ref(), target.id(), true, true)?;
        rect = intersect_edges(rect, rect_edges(&clipped))?;
    }
    // The target's own clip-path applies before any ancestor's clipping.
    if has_clip_path(target) {
        let border_box = rect_edges(&bounding_rect_for_node(doc, target));
        if let Some(shape) = clip_path_edges(target, border_box) {
            rect = intersect_edges(rect, shape)?;
        }
    }
    let mut node = target;
    for _ in 0..4096 {
        let Some(id) = containing_block_of(doc, node) else {
            return root.is_none().then_some(rect);
        };
        if Some(id) == root {
            return Some(rect);
        }
        let next = doc.get_node(id)?;
        if next.id() == node.id() {
            break;
        }
        node = next;
        let is_body = node.parent_id() == Some(root_element.id())
            && node
                .element_data()
                .is_some_and(|e| &*e.name.local == "body");
        if id == root_element.id() || (is_body && body_propagates) {
            // The document scroller's scrollMargin is applied to the root rectangle in
            // `intersection_geometry`; its element box clips nothing here.
            continue;
        }
        let (clip_x, clip_y) = overflow_clips(node);
        // Asked before the box is read: a table row's box is the union of its cells, too much
        // to work out for every ancestor of every observed target when it clips nothing.
        if !clip_x && !clip_y && !has_clip_path(node) {
            continue;
        }
        let border_box = rect_edges(&bounding_rect_for_node(doc, node));
        let shape_clip = clip_path_edges(node, border_box);
        if !clip_x && !clip_y && shape_clip.is_none() {
            continue;
        }
        let padding_box = padding_edges(node, border_box);
        let grow = |[l, t, r, b]: [f32; 4]| {
            // scrollMargin grows the scrollport of a real scroll container only;
            // a non-scrollable ancestor, or `overflow: clip`, has no scrollport.
            if !has_layout_data(node) || !is_scroll_container(node) {
                return [l, t, r, b];
            }
            let [top, right, bottom, left] = resolve_margins(
                scroll_margin,
                padding_box[2] - padding_box[0],
                padding_box[3] - padding_box[1],
            );
            [l - left, t - top, r + right, b + bottom]
        };
        let mut clip = grow(padding_box);
        if !clip_x {
            (clip[0], clip[2]) = (f32::NEG_INFINITY, f32::INFINITY);
        }
        if !clip_y {
            (clip[1], clip[3]) = (f32::NEG_INFINITY, f32::INFINITY);
        }
        if let Some(shape) = shape_clip {
            clip = intersect_edges(clip, grow(shape))?;
        }
        rect = intersect_edges(rect, clip)?;
    }
    root.is_none().then_some(rect)
}

/// Whether the node's own display generates a box. `display: contents` and
/// `display: none` have no box to intersect.
fn generates_own_box(node: &Node) -> bool {
    use style::values::specified::box_::DisplayOutside;
    node.display_constructed_as().outside() != DisplayOutside::None
}

fn has_clip_path(node: &Node) -> bool {
    use style::values::computed::basic_shape::ClipPath;
    node.primary_styles()
        .is_some_and(|styles| !matches!(styles.get_clip_path().clone(), ClipPath::None))
}

/// Whether the node draws inside an SVG host's canvas, where only that canvas holds the
/// `clip-path` references of its ancestors.
fn is_svg_canvas_descendant(node: &Node) -> bool {
    node.element_data()
        .is_some_and(|elem| *elem.namespace() == ns!(svg) && elem.svg_image_data().is_none())
}

fn clip_path_edges(node: &Node, [l, t, r, b]: [f32; 4]) -> Option<[f32; 4]> {
    use style::values::computed::basic_shape::ClipPath;
    use style::values::computed::CSSPixelLength;
    use style::values::generics::basic_shape::{GenericBasicShape, ShapeBox, ShapeGeometryBox};
    let clip_path = node.primary_styles()?.get_clip_path().clone();
    let layout = node.final_layout();
    let reference = |geometry: &ShapeGeometryBox| match geometry {
        ShapeGeometryBox::ShapeBox(ShapeBox::PaddingBox) => padding_edges(node, [l, t, r, b]),
        ShapeGeometryBox::FillBox | ShapeGeometryBox::ShapeBox(ShapeBox::ContentBox) => {
            let [l, t, r, b] = padding_edges(node, [l, t, r, b]);
            let p = layout.padding;
            [
                l + p.left,
                t + p.top,
                (r - p.right).max(l + p.left),
                (b - p.bottom).max(t + p.top),
            ]
        }
        _ => [l, t, r, b],
    };
    match clip_path {
        ClipPath::Box(geometry) => Some(reference(&geometry)),
        ClipPath::Shape(shape, geometry) => {
            let GenericBasicShape::Rect(inset) = &*shape else {
                return None;
            };
            let [l, t, r, b] = reference(&geometry);
            let px = |lp: &::style::values::computed::LengthPercentage, basis: f32| {
                lp.resolve(CSSPixelLength::new(basis)).px()
            };
            let (w, h) = (r - l, b - t);
            let left = l + px(&inset.rect.3, w);
            let top = t + px(&inset.rect.0, h);
            Some([
                left,
                top,
                (r - px(&inset.rect.1, w)).max(left),
                (b - px(&inset.rect.2, h)).max(top),
            ])
        }
        _ => None,
    }
}

/// Document-space scroll compensation shared by geometry and IntersectionObserver.
/// A viewport-fixed box stays put on screen, so its document-space position adds the scroll.
pub(crate) fn fixed_scroll_anchor(doc: &BaseDocument, node: &blitz_dom::Node) -> (f32, f32) {
    let root_element_id = doc.root_element().id();
    let mut cur = Some(node);
    while let Some(n) = cur {
        let cb = n.containing_block().and_then(|id| doc.get_node(id));
        if n.taffy_position() == Position::Fixed {
            return match cb {
                Some(cb) if cb.id() == root_element_id => {
                    let viewport_scroll = doc.tree().fixed_anchor_scroll();
                    (
                        cb.scroll_offset().x as f32 + viewport_scroll.x as f32,
                        cb.scroll_offset().y as f32 + viewport_scroll.y as f32,
                    )
                }
                // A fixed box inside a transformed ancestor scrolls with it.
                _ => (0.0, 0.0),
            };
        }
        cur = cb;
    }
    (0.0, 0.0)
}

/// `Node::absolute_position(0, 0)` in doc space: pinned for boxes in a
/// viewport-fixed box (see [`fixed_scroll_anchor`]).
pub(crate) fn doc_position(doc: &BaseDocument, node: &Node) -> Point<f32> {
    let pos = node.absolute_position(0.0, 0.0);
    let (x, y) = fixed_scroll_anchor(doc, node);
    Point {
        x: pos.x + x,
        y: pos.y + y,
    }
}

fn union_edges(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn is_table_root(node: &Node) -> bool {
    node.flags.is_table_root()
        && node
            .element_data()
            .is_some_and(|e| matches!(e.special_data(), SpecialElementData::TableRoot(_)))
}

/// The table whose grid places a row's cells: the nearest table ancestor, or the anonymous
/// table blitz wraps around misparented rows and row groups, which keep their DOM parent.
fn table_root_of<'a>(doc: &'a BaseDocument, node: &Node) -> Option<&'a Node> {
    use style::values::specified::box_::DisplayInside;
    let mut child = node.id();
    let mut parent = doc.get_node(node.parent_id()?)?;
    loop {
        if is_table_root(parent) {
            return Some(parent);
        }
        let wrapper = parent.layout_children().and_then(|ids| {
            ids.iter().find_map(|&id| {
                doc.get_node(id).filter(|n| {
                    n.is_anonymous() && is_table_root(n) && n.children().contains(child)
                })
            })
        });
        if wrapper.is_some() {
            return wrapper;
        }
        let inside = parent.primary_styles()?.clone_display().inside();
        if !matches!(
            inside,
            DisplayInside::TableRowGroup
                | DisplayInside::TableHeaderGroup
                | DisplayInside::TableFooterGroup
                | DisplayInside::Contents
        ) {
            return None;
        }
        child = parent.id();
        parent = doc.get_node(parent.parent_id()?)?;
    }
}

#[cfg(test)]
thread_local! {
    static TABLE_PART_RECTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many row and row-group boxes were worked out since the last call: a test's proof that
/// a walk with no use for them asked for none.
#[cfg(test)]
pub(crate) fn take_table_part_rects() -> usize {
    TABLE_PART_RECTS.with(|count| count.replace(0))
}

/// Blitz lays a table out as a grid of its cells, so rows and row groups get no box of their
/// own; theirs is the union of `cell_rect` over their cells, when they hold any.
pub(crate) fn table_part_rect(
    doc: &BaseDocument,
    node: &Node,
    cell_rect: impl Fn(&Node) -> Option<Rect>,
) -> Option<Rect> {
    use style::values::specified::box_::DisplayInside;
    let inside = node.primary_styles()?.clone_display().inside();
    if !matches!(
        inside,
        DisplayInside::TableRow
            | DisplayInside::TableRowGroup
            | DisplayInside::TableHeaderGroup
            | DisplayInside::TableFooterGroup
    ) {
        return None;
    }
    let root = table_root_of(doc, node)?;
    let SpecialElementData::TableRoot(table) = root.element_data()?.special_data() else {
        return None;
    };
    #[cfg(test)]
    TABLE_PART_RECTS.with(|count| count.set(count.get() + 1));
    // A cell spanning rows runs past the bottom of its first row, and of its row group when the
    // span crosses one. Blitz reads rowspan only on table-cell boxes.
    let spans_rows = |cell: &Node| {
        cell.attr(local_name!("rowspan"))
            .and_then(|v| v.parse::<u16>().ok())
            .is_some_and(|v| v > 1)
            && cell
                .primary_styles()
                .is_some_and(|s| s.clone_display().inside() == DisplayInside::TableCell)
    };
    let in_part = |row: usize| {
        table
            .rows
            .get(row)
            .is_some_and(|row| row.node_id == node.id() || row.group == Some(node.id()))
    };
    let mut all: Option<[f32; 4]> = None;
    let mut spanned = false;
    for cell in &table.cells {
        if !in_part(usize::from(cell.row)) {
            continue;
        }
        let Some(cell_node) = doc.get_node(cell.node_id) else {
            continue;
        };
        let Some(edges) = cell_rect(cell_node).map(|r| rect_edges(&r)) else {
            continue;
        };
        all = Some(all.map_or(edges, |a| union_edges(a, edges)));
        spanned |= spans_rows(cell_node);
    }
    let [left, top, right, mut bottom] = all?;
    // The part ends where the next row with cells of its own starts, less the spacing between
    // them: a spanning cell would otherwise carry it over that row.
    let next_row = (0..table.rows.len())
        .rev()
        .find(|row| spanned && in_part(*row))
        .and_then(|last| {
            let rows = table.cells.iter().map(|cell| usize::from(cell.row));
            rows.filter(|row| *row > last).min()
        });
    let next_top = next_row.and_then(|next| {
        table
            .cells
            .iter()
            .filter(|cell| usize::from(cell.row) == next)
            .filter_map(|cell| cell_rect(doc.get_node(cell.node_id)?))
            .map(|rect| rect_edges(&rect)[1])
            .reduce(f32::min)
    });
    if let Some(next_top) = next_top {
        let spacing = table.style.gap.height.resolve_or_zero(None, |_, _| 0.0);
        bottom = bottom.min(next_top - spacing).max(top);
    }
    Some(Rect::resolved(left, top, right - left, bottom - top))
}

pub(crate) fn layout_box_rect(doc: &BaseDocument, node: &Node) -> Rect {
    let pos = doc_position(doc, node);
    let size = node.final_layout().size;
    Rect::resolved(
        pos.x + node.scroll_offset().x as f32,
        pos.y + node.scroll_offset().y as f32,
        size.width,
        size.height,
    )
}

/// A caption's margin box: CSS 2.1 gives the table wrapper the caption's margins, and the
/// table's client and scroll boxes include it.
fn margin_box_rect(doc: &BaseDocument, node: &Node) -> Rect {
    let rect = layout_box_rect(doc, node);
    let margin = node.final_layout().margin;
    Rect::resolved(
        rect.x - margin.left,
        rect.y - margin.top,
        rect.width + margin.left + margin.right,
        rect.height + margin.top + margin.bottom,
    )
}

/// The border box CSSOM View's table `client*` and `scroll*` read: the table wrapper's box for
/// a table (grid plus captions), the cells' union for a row or row group, and the node's own
/// box for a cell or caption. `None` for everything else.
pub(crate) fn table_part_box_rect(doc: &BaseDocument, node: &Node) -> Option<Rect> {
    use style::values::specified::box_::{DisplayInside, DisplayOutside};
    let display = node.primary_styles()?.clone_display();
    let inside = display.inside();
    if inside == DisplayInside::Table {
        // A boxless table (inside `display: none`) has no client box.
        if !has_layout_data(node) {
            return None;
        }
        let mut rect = layout_box_rect(doc, node);
        // Blitz lays captions as grid rows inside the table's box; CSS puts them outside the
        // grid, in the table wrapper. Rebuild the wrapper from the grid box and the captions.
        // A table with no children never becomes a table root and has no captions.
        let Some(element) = node.element_data() else {
            return Some(rect);
        };
        let SpecialElementData::TableRoot(table) = element.special_data() else {
            return Some(rect);
        };
        let mut captions = Vec::new();
        for child_id in node.children().iter() {
            let Some(child) = doc.get_node(child_id) else {
                continue;
            };
            let is_caption = child
                .primary_styles()
                .is_some_and(|s| s.clone_display().outside() == DisplayOutside::TableCaption);
            if is_caption {
                captions.push(margin_box_rect(doc, child));
            }
        }
        if captions.is_empty() {
            return Some(rect);
        }
        // `border-spacing` is the grid's row and column gap, and zero in the collapsed model.
        let spacing_x = table.style.gap.width.resolve_or_zero(None, |_, _| 0.0);
        let spacing_y = table.style.gap.height.resolve_or_zero(None, |_, _| 0.0);
        // `compensate_caption_margin` insets a caption's inline margins by one border-spacing,
        // so its margin box is that much narrower than the author's outer box.
        let caption_width = captions
            .iter()
            .map(|caption| caption.width + 2.0 * spacing_x)
            .fold(0.0, f32::max);
        let caption_height: f32 = captions.iter().map(|caption| caption.height).sum();
        rect.width = rect.width.max(caption_width);
        rect.height = if table.style.size.height.is_auto() {
            // An auto height already contains the captions. The wrapper drops the outer spacing
            // around them and the gaps that separate them from the content rows, which CSS
            // places outside the grid.
            let content_rows = table.rows.len().saturating_sub(captions.len());
            let extra_gaps = if content_rows > 0 {
                captions.len()
            } else {
                captions.len() + 1
            };
            (rect.height - spacing_y * extra_gaps as f32).max(caption_height)
        } else {
            // A definite height is the grid's border box, so the captions sit outside it.
            rect.height + caption_height
        };
        return Some(rect);
    }
    if matches!(
        inside,
        DisplayInside::TableRow
            | DisplayInside::TableRowGroup
            | DisplayInside::TableHeaderGroup
            | DisplayInside::TableFooterGroup
    ) {
        return table_part_rect(doc, node, |cell| Some(layout_box_rect(doc, cell)));
    }
    if inside == DisplayInside::TableCell || display.outside() == DisplayOutside::TableCaption {
        return Some(layout_box_rect(doc, node));
    }
    None
}

/// The node's border box in document space, unclipped: CSSOM View's
/// `getBoundingClientRect` ignores ancestor overflow and `clip-path`, and the Intersection
/// Observer narrows only its intersection rect (`clip_to_containing_blocks`).
#[cfg_attr(hotpath_wasm, hotpath::measure)]
pub(crate) fn bounding_rect_for_node(doc: &HtmlDocument, node: &Node) -> Rect {
    let mut ancestor = Some(node);
    while let Some(n) = ancestor {
        if let Some(styles) = n.primary_styles() {
            use style::values::specified::box_::{DisplayInside, DisplayOutside};
            let display = styles.clone_display();
            let is_none = display.outside() == DisplayOutside::None
                && display.inside() == DisplayInside::None;
            let is_self_boxless =
                std::ptr::eq(n, node) && display.outside() == DisplayOutside::None;
            if is_none || is_self_boxless {
                return Rect {
                    x: 0.0,
                    y: 0.0,
                    width: -1.0,
                    height: -1.0,
                    has_box: None,
                };
            }
        }
        ancestor = n.parent_id().and_then(|p| doc.get_node(p));
    }
    // Only box-bearing nodes have Blitz layout storage; text nodes use their
    // inline geometry, while comments and other non-box nodes have no rect.
    if !has_layout_data(node) {
        return match node.data {
            NodeData::Text(_) => text_node_rect(doc.as_ref(), node).unwrap_or(Rect::ZERO),
            _ => Rect::ZERO,
        };
    }
    let cell_rect =
        |cell: &Node| Some(bounding_rect_for_node(doc, cell)).filter(|r| r.has_box == Some(true));
    if let Some(rect) = table_part_rect(doc, node, cell_rect) {
        return rect;
    }
    // `absolute_position` subtracts this node's scroll as well as its ancestors';
    // add it back because scrolling content does not move the border box.
    let raw_pos = doc_position(doc, node);
    let pos = Point {
        x: raw_pos.x + node.scroll_offset().x as f32,
        y: raw_pos.y + node.scroll_offset().y as f32,
    };
    let size = node.final_layout().size;
    if size.width <= 0.0 || size.height <= 0.0 {
        // Clipping never moves a border box, so `getBoundingClientRect` reports the
        // unclipped canvas box and only `intersectionRect` applies the SVG clips.
        if let Some(rect) = svg_descendant_rect_for_node(doc.as_ref(), node.id(), true, false) {
            return rect;
        }
        if let Some(rect) = inline_aware_rect_for_node(doc, node.id(), true) {
            return rect;
        }
    }
    if let Some(rect) = transformed_rect_for_node(doc, node.id()) {
        return rect;
    }
    Rect::resolved(pos.x, pos.y, size.width, size.height)
}

// offsetWidth and offsetHeight ignore the element's and its ancestors' transforms (CSSOM View),
// so this is bounding_rect_for_node's size before any transform applies.
fn untransformed_size_for_node(doc: &HtmlDocument, node: &Node) -> (f32, f32) {
    // A cell with no box sits at the document origin and would stretch the union to it; the
    // rect path leaves such a cell out too.
    let cell_rect = |cell: &Node| generates_box(doc, cell).then(|| layout_box_rect(doc, cell));
    if let Some(rect) = table_part_rect(doc, node, cell_rect) {
        return (rect.width, rect.height);
    }
    let size = node.final_layout().size;
    if size.width <= 0.0 || size.height <= 0.0 {
        // A clipped-away box still has its full size, so the offsets read the unclipped one.
        let fallback = svg_descendant_rect_for_node(doc.as_ref(), node.id(), false, false)
            .or_else(|| inline_aware_rect_for_node(doc, node.id(), false));
        if let Some(rect) = fallback {
            return (rect.width, rect.height);
        }
    }
    (size.width, size.height)
}

fn transformed_rect_for_node(doc: &BaseDocument, node_id: NodeId) -> Option<Rect> {
    let size = doc.get_node(node_id)?.final_layout().size;
    let (composed, scale) = composed_transform_for_node(doc, node_id)?;

    let local = kurbo::Rect::new(
        0.0,
        0.0,
        size.width as f64 * scale,
        size.height as f64 * scale,
    );
    let rect = composed.transform_rect_bbox(local);
    Some(Rect::resolved(
        (rect.x0 / scale) as f32,
        (rect.y0 / scale) as f32,
        ((rect.x1 - rect.x0) / scale) as f32,
        ((rect.y1 - rect.y0) / scale) as f32,
    ))
}

// The TypeScript shape of OffsetMetrics.
#[wasm_bindgen(typescript_custom_section)]
const TS_OFFSET_METRICS: &str = r#"
export interface KsOffsetMetrics {
    parent: number;
    top: number;
    left: number;
    width: number;
    height: number;
}
"#;

#[derive(Debug)]
pub(crate) struct OffsetMetrics {
    pub(crate) parent: f64,
    pub(crate) top: f64,
    pub(crate) left: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

/// One line's contribution to an inline node's bounds: `(line index, (x0, y0, x1, y1))`.
type LineBounds = (usize, (f32, f32, f32, f32));

/// Where an inline root's layout coordinates start in the viewport, and how they reach it.
struct InlineOrigin {
    /// The root's absolute position in the viewport.
    x: f32,
    y: f32,
    /// The content-box offset inside the root.
    content_x: f32,
    content_y: f32,
    /// The root's own scroll offset.
    scroll_x: f32,
    scroll_y: f32,
    /// Vertical writing-mode rotation matching `blitz-paint`'s `VerticalText`.
    vertical: Option<VerticalInline>,
    /// The composed ancestor transform, with the viewport scale it was composed at.
    composed: Option<(kurbo::Affine, f64)>,
}

/// Vertical writing-mode line mapping matching `blitz-paint`'s `VerticalText::line_transform`.
/// Parley lays inline content out horizontally; vertical writing modes rotate each line 90°
/// clockwise around the content-box origin and translate it along the physical block axis.
#[derive(Clone, Copy)]
struct VerticalInline {
    block_extent: f32,
    block_offset: f32,
    rl: bool,
}

impl VerticalInline {
    fn for_root(inline_root: &Node, block_offset: f32) -> Option<Self> {
        let writing_mode = inline_root.primary_styles()?.writing_mode;
        if !writing_mode.is_vertical() {
            return None;
        }
        let layout = inline_root.final_layout();
        let block_extent = (layout.size.width
            - layout.padding.left
            - layout.padding.right
            - layout.border.left
            - layout.border.right)
            .max(0.0);
        Some(Self {
            block_extent,
            block_offset,
            rl: writing_mode.is_vertical_rl(),
        })
    }

    fn map_line_rect(
        self,
        lx0: f32,
        ly0: f32,
        lx1: f32,
        ly1: f32,
        block_min: f32,
        block_max: f32,
    ) -> (f32, f32, f32, f32) {
        let block_start = if self.rl {
            self.block_extent - self.block_offset
        } else {
            self.block_offset + block_min + block_max
        };
        (block_start - ly1, lx0, block_start - ly0, lx1)
    }
}

impl InlineOrigin {
    /// `transformed` false leaves the ancestors' transforms out, for sizes CSSOM View gives
    /// before any transform applies.
    fn new(doc: &HtmlDocument, inline_root: &Node, block_offset: f32, transformed: bool) -> Self {
        let root_abs = doc_position(doc, inline_root);
        let root_layout = inline_root.final_layout();
        let scroll = inline_root.scroll_offset();
        let vertical = VerticalInline::for_root(inline_root, block_offset);
        InlineOrigin {
            x: root_abs.x,
            y: root_abs.y,
            content_x: root_layout.padding.left + root_layout.border.left,
            content_y: root_layout.padding.top
                + root_layout.border.top
                + if vertical.is_some() {
                    0.0
                } else {
                    block_offset
                },
            scroll_x: scroll.x as f32,
            scroll_y: scroll.y as f32,
            vertical,
            composed: transformed
                .then(|| composed_transform_for_node(doc.as_ref(), inline_root.id()))
                .flatten(),
        }
    }

    /// Viewport bounds of a parley-space rect on a line spanning `block_min..block_max`.
    fn line_bounds(
        &self,
        lx0: f32,
        ly0: f32,
        lx1: f32,
        ly1: f32,
        block_min: f32,
        block_max: f32,
    ) -> (f32, f32, f32, f32) {
        let (rx0, ry0, rx1, ry1) = match self.vertical {
            Some(v) => v.map_line_rect(lx0, ly0, lx1, ly1, block_min, block_max),
            None => (lx0, ly0, lx1, ly1),
        };
        self.bounds(
            self.x + self.content_x + rx0,
            self.y + self.content_y + ry0,
            self.x + self.content_x + rx1,
            self.y + self.content_y + ry1,
        )
    }

    /// Viewport bounds of layout coordinates inside the inline root.
    fn bounds(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> (f32, f32, f32, f32) {
        let Some((composed, scale)) = self.composed.as_ref() else {
            return (x0, y0, x1, y1);
        };
        let local = kurbo::Rect::new(
            (x0 - self.x - self.scroll_x) as f64 * scale,
            (y0 - self.y - self.scroll_y) as f64 * scale,
            (x1 - self.x - self.scroll_x) as f64 * scale,
            (y1 - self.y - self.scroll_y) as f64 * scale,
        );
        let transformed = composed.transform_rect_bbox(local);
        (
            (transformed.x0 / scale) as f32,
            (transformed.y0 / scale) as f32,
            (transformed.x1 / scale) as f32,
            (transformed.y1 / scale) as f32,
        )
    }
}

/// Ancestor steps allowed between a styled node and the queried inline node.
const MAX_INLINE_ANCESTOR_STEPS: usize = 32;

/// Whether `styled_id` is positioned out of flow (`position: absolute | fixed`).
fn is_out_of_flow(base: &BaseDocument, styled_id: NodeId) -> bool {
    use style::properties::generated::longhands::position::computed_value::T as Position;
    base.get_node(styled_id)
        .and_then(|n| n.primary_styles())
        .is_some_and(|s| {
            matches!(
                *s.get_box().get_position(),
                Position::Absolute | Position::Fixed
            )
        })
}

/// Whether a glyph run or inline box styled by `styled_id` belongs to `node_id`'s bounds:
/// `node_id` itself, or an in-flow descendant of it inside `inline_root`.
fn contributes_to_inline_bounds(
    base: &BaseDocument,
    inline_root: NodeId,
    node_id: NodeId,
    styled_id: NodeId,
) -> bool {
    if styled_id == node_id {
        return true;
    }
    if is_out_of_flow(base, styled_id) {
        return false;
    }

    let mut current = styled_id;
    for _ in 0..MAX_INLINE_ANCESTOR_STEPS {
        let Some(node) = base.get_node(current) else {
            return false;
        };
        let Some(parent) = node.parent_id() else {
            return false;
        };
        if parent == node_id {
            return true;
        }
        if parent == inline_root {
            return false;
        }
        if is_out_of_flow(base, parent) {
            return false;
        }
        current = parent;
    }
    false
}

/// Whether a span's box decorations paint any padding or border.
fn has_padding_or_border(decorations: &parley::style::BoxDecorations<TextBrush>) -> bool {
    decorations.padding_inline_start > 0.0
        || decorations.padding_inline_end > 0.0
        || decorations.padding_block_start > 0.0
        || decorations.padding_block_end > 0.0
        || decorations.border_inline_start_width > 0.0
        || decorations.border_inline_end_width > 0.0
        || decorations.border_block_start_width > 0.0
        || decorations.border_block_end_width > 0.0
}

/// Per-line viewport bounds of an inline node, from the inline fragments and the glyph runs and
/// inline boxes each line holds. `DOM.getContentQuads` returns one quad per line, so Puppeteer's
/// click point lands inside the first fragment of a link that wraps.
fn inline_line_rects_for_node(
    doc: &HtmlDocument,
    node_id: NodeId,
    transformed: bool,
) -> Option<Vec<Rect>> {
    let base: &BaseDocument = doc.as_ref();
    let node = base.get_node(node_id)?;
    // A block that holds its own lines has a box even at zero size, and text overflowing it is not
    // its geometry; only content laid out in an ancestor's lines takes its rects from them.
    if node.flags.is_inline_root() {
        return None;
    }
    let inline_root = node.inline_root_ancestor()?;
    let elem = inline_root.element_data()?;
    let inline = elem.inline_layout_data()?;
    let layout = inline.layout(node.tree());
    let lines: Vec<parley::layout::Line<'_, TextBrush>> = layout.lines().collect();

    let origin = InlineOrigin::new(doc, inline_root, inline.block_offset, transformed);
    let accepted = |styled_id: NodeId| {
        contributes_to_inline_bounds(base, inline_root.id(), node_id, styled_id)
    };

    let mut entries = Vec::new();
    collect_fragment_bounds(
        &mut entries,
        layout.styles(),
        &lines,
        layout.span_fragments(),
        node_id,
        &origin,
    );
    collect_item_bounds(&mut entries, &lines, &origin, &accepted);
    merge_line_bounds(entries)
}

/// Fragments contribute only the queried inline's own padding and border. Its text and atomic
/// children come from the glyph runs and in-flow inline boxes below.
fn collect_fragment_bounds(
    entries: &mut Vec<LineBounds>,
    styles: &[parley::layout::Style<TextBrush>],
    lines: &[parley::layout::Line<'_, TextBrush>],
    fragments: &[parley::layout::SpanFragment],
    node_id: NodeId,
    origin: &InlineOrigin,
) {
    for fragment in fragments {
        let Some(style) = styles.get(fragment.style_index as usize) else {
            continue;
        };
        let Some(decorations) = style.box_decorations.as_deref() else {
            continue;
        };
        if style.brush.id != node_id || !has_padding_or_border(decorations) {
            continue;
        }
        let Some(metrics) = lines
            .get(fragment.line_index as usize)
            .map(|line| line.metrics())
        else {
            continue;
        };

        let x_origin = metrics.inline_min_coord + metrics.offset;
        entries.push((
            fragment.line_index as usize,
            origin.line_bounds(
                x_origin + fragment.x_start,
                metrics.block_min_coord,
                x_origin + fragment.x_end,
                metrics.block_max_coord,
                metrics.block_min_coord,
                metrics.block_max_coord,
            ),
        ));
    }
}

/// The glyph runs and in-flow inline boxes of every line that belong to the queried inline.
fn collect_item_bounds(
    entries: &mut Vec<LineBounds>,
    lines: &[parley::layout::Line<'_, TextBrush>],
    origin: &InlineOrigin,
    accepted: &impl Fn(NodeId) -> bool,
) {
    for (line_index, line) in lines.iter().enumerate() {
        let line_metrics = line.metrics();
        for item in line.items() {
            let Some(bounds) = item_bounds(
                item,
                origin,
                line_metrics.block_min_coord,
                line_metrics.block_max_coord,
                accepted,
            ) else {
                continue;
            };
            entries.push((line_index, bounds));
        }
    }
}

fn item_bounds(
    item: parley::layout::PositionedLayoutItem<'_, TextBrush>,
    origin: &InlineOrigin,
    block_min: f32,
    block_max: f32,
    accepted: &impl Fn(NodeId) -> bool,
) -> Option<(f32, f32, f32, f32)> {
    match item {
        parley::layout::PositionedLayoutItem::GlyphRun(run) if accepted(run.style().brush.id) => {
            // Glyph-run coordinates include the line's alignment offset.
            let metrics = run.run().font_metrics();
            let baseline = run.baseline();
            let lx0 = run.offset();
            let lx1 = lx0 + run.advance();
            let ly0 = baseline - metrics.ascent;
            let ly1 = baseline + metrics.descent;
            Some(origin.line_bounds(lx0, ly0, lx1, ly1, block_min, block_max))
        }
        parley::layout::PositionedLayoutItem::InlineBox(ibox)
            if !TextLayout::is_margin_spacer(ibox.id) && accepted(NodeId::from_u64(ibox.id)) =>
        {
            Some(origin.line_bounds(
                ibox.x,
                ibox.y,
                ibox.x + ibox.width,
                ibox.y + ibox.height,
                block_min,
                block_max,
            ))
        }
        _ => None,
    }
}

/// Unions the entries into one rect per line, in line order.
fn merge_line_bounds(entries: Vec<LineBounds>) -> Option<Vec<Rect>> {
    let mut per_line: Vec<LineBounds> = Vec::new();
    for (line_index, (x0, y0, x1, y1)) in entries {
        match per_line.iter_mut().find(|(index, _)| *index == line_index) {
            Some((_, (ax0, ay0, ax1, ay1))) => {
                *ax0 = ax0.min(x0);
                *ay0 = ay0.min(y0);
                *ax1 = ax1.max(x1);
                *ay1 = ay1.max(y1);
            }
            None => per_line.push((line_index, (x0, y0, x1, y1))),
        }
    }
    if per_line.is_empty() {
        return None;
    }

    per_line.sort_unstable_by_key(|(line_index, _)| *line_index);
    Some(
        per_line
            .into_iter()
            .map(|(_, (x0, y0, x1, y1))| Rect::resolved(x0, y0, x1 - x0, y1 - y0))
            .collect(),
    )
}

/// Union of the per-line inline bounds, for getBoundingClientRect.
fn inline_aware_rect_for_node(
    doc: &HtmlDocument,
    node_id: NodeId,
    transformed: bool,
) -> Option<Rect> {
    let rects = inline_line_rects_for_node(doc, node_id, transformed)?;
    let (min_x, min_y, max_x, max_y) =
        rects
            .iter()
            .fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |acc, rect| {
                (
                    acc.0.min(rect.x),
                    acc.1.min(rect.y),
                    acc.2.max(rect.x + rect.width),
                    acc.3.max(rect.y + rect.height),
                )
            });
    Some(Rect::resolved(min_x, min_y, max_x - min_x, max_y - min_y))
}

/// Viewport-space bounds of a text node's laid-out text: the union of
/// the per-line selection rects over the node's byte range in its
/// inline root, the same geometry the selection highlight paints. None
/// when the text was not laid out (whitespace-only, or collapsed away).
fn text_node_rect(doc: &BaseDocument, node: &Node) -> Option<Rect> {
    // Anonymous blocks wrap loose text and are only on the layout chain.
    let mut cur = node.layout_parent_id().or(node.parent_id());
    let mut inline_root = None;
    for _ in 0..512 {
        let n = doc.get_node(cur?)?;
        if n.flags.is_inline_root() {
            inline_root = Some(n);
            break;
        }
        cur = n.layout_parent_id().or(n.parent_id());
    }
    let inline_root = inline_root?;
    let inline = inline_root.element_data()?.inline_layout_data()?;
    let range = inline
        .node_ranges(node.tree())
        .iter()
        .find(|(id, _)| *id == node.id())?
        .1
        .clone();
    let layout = inline.layout(node.tree());
    let scale = layout.scale();
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let scale_f64 = scale as f64;
    let vertical = VerticalInline::for_root(inline_root, inline.block_offset);
    let anchor = Cursor::from_byte_index(layout, range.start, Affinity::Downstream);
    let focus = Cursor::from_byte_index(layout, range.end, Affinity::Downstream);
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    parley::Selection::new(anchor, focus).geometry_with(layout, |r, line_index| {
        let (rx0, ry0, rx1, ry1) = if let Some(v) = vertical {
            let (bmin, bmax) = layout
                .get(line_index)
                .map(|line| {
                    let m = line.metrics();
                    (m.block_min_coord / scale, m.block_max_coord / scale)
                })
                .unwrap_or((r.y0 as f32 / scale, r.y1 as f32 / scale));
            let (mx0, my0, mx1, my1) = v.map_line_rect(
                (r.x0 / scale_f64) as f32,
                (r.y0 / scale_f64) as f32,
                (r.x1 / scale_f64) as f32,
                (r.y1 / scale_f64) as f32,
                bmin,
                bmax,
            );
            (mx0 as f64, my0 as f64, mx1 as f64, my1 as f64)
        } else {
            (
                r.x0 / scale_f64,
                r.y0 / scale_f64,
                r.x1 / scale_f64,
                r.y1 / scale_f64,
            )
        };
        x0 = x0.min(rx0);
        y0 = y0.min(ry0);
        x1 = x1.max(rx1);
        y1 = y1.max(ry1);
    });
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let root_layout = inline_root.final_layout();
    let origin_x = (root_layout.padding.left + root_layout.border.left) as f64;
    let origin_y = (root_layout.padding.top
        + root_layout.border.top
        + if vertical.is_some() {
            0.0
        } else {
            inline.block_offset
        }) as f64;
    let local = kurbo::Rect::new(origin_x + x0, origin_y + y0, origin_x + x1, origin_y + y1);
    // Text scrolls with its inline root's content. absolute_position
    // already subtracts the root's own scroll offset; the composed
    // transform maps the unscrolled box, so that branch subtracts it.
    let rect = match composed_transform_for_node(doc, inline_root.id()) {
        Some((composed, device)) => {
            let scroll = inline_root.scroll_offset();
            let local = local - kurbo::Vec2::new(scroll.x, scroll.y);
            let r = composed.transform_rect_bbox(local.scale_from_origin(device));
            r.scale_from_origin(1.0 / device)
        }
        None => {
            let abs = inline_root.absolute_position(0.0, 0.0);
            local + kurbo::Vec2::new(abs.x as f64, abs.y as f64)
        }
    };
    Some(Rect::resolved(
        rect.x0 as f32,
        rect.y0 as f32,
        rect.width() as f32,
        rect.height() as f32,
    ))
}

/// Return a snapshot element's transformed object bounds, unioning children
/// when usvg omits a wrapper.
fn svg_canvas_bbox(
    doc: &BaseDocument,
    tree: &usvg::Tree,
    host: &Node,
    node: &Node,
    depth: u32,
    clipped: bool,
) -> Option<usvg::Rect> {
    let elem = node.element_data()?;
    let synthetic;
    let key: &str = match elem.attr(local_name!("id")).filter(|s| !s.is_empty()) {
        Some(id) => id,
        None => {
            synthetic = host.svg_snapshot_id(node.id())?;
            &synthetic
        }
    };
    if let Some(unode) = tree.node_by_id(key) {
        // usvg gives a kept node with no geometry, such as an empty `<g>`, no box; Chrome reports
        // an empty box at the node's transformed origin.
        let bbox = unode.abs_bounding_box().or_else(|| {
            usvg::Rect::from_xywh(0.0, 0.0, 0.0, 0.0)?.transform(unode.abs_transform())
        })?;
        return match clipped {
            true => svg_apply_ancestor_clips(doc, tree, host, node, bbox),
            false => Some(bbox),
        };
    }
    if depth >= 32 {
        return None;
    }
    let mut union: Option<usvg::Rect> = None;
    for child_id in node.children() {
        let Some(child) = doc.get_node(child_id) else {
            continue;
        };
        if child.element_data().is_none() {
            continue;
        }
        let Some(r) = svg_canvas_bbox(doc, tree, host, child, depth + 1, clipped) else {
            continue;
        };
        union = Some(match union {
            None => r,
            Some(u) => usvg::Rect::from_ltrb(
                u.left().min(r.left()),
                u.top().min(r.top()),
                u.right().max(r.right()),
                u.bottom().max(r.bottom()),
            )?,
        });
    }
    union
}

/// A clip path's own box. usvg builds the implicit viewport clip of a nested `<svg>` by hand
/// and never computes the boxes of that clip path's root, so the root reports an all-zero box
/// while its children carry the clip's real extent.
fn svg_clip_path_bbox(clip: &usvg::ClipPath) -> Option<usvg::Rect> {
    let root = clip.root();
    if let Some(bbox) = root.bounding_box() {
        if bbox.width() > 0.0 && bbox.height() > 0.0 {
            return Some(bbox);
        }
    }
    // A clip path's root is its own coordinate space, so the children's absolute boxes are
    // already relative to it.
    let mut union: Option<usvg::Rect> = None;
    for child in root.children() {
        let Some(child) = child.abs_bounding_box() else {
            continue;
        };
        union = Some(match union {
            None => child,
            Some(current) => usvg::Rect::from_ltrb(
                current.left().min(child.left()),
                current.top().min(child.top()),
                current.right().max(child.right()),
                current.bottom().max(child.bottom()),
            )?,
        });
    }
    union
}

/// Intersects a canvas-space box with the clip-path of the node and each SVG ancestor, the way
/// an SVG `clip-path="url(#id)"` on a wrapping `<g>` clips the target it holds.
fn svg_apply_ancestor_clips(
    doc: &BaseDocument,
    tree: &usvg::Tree,
    host: &Node,
    node: &Node,
    mut bbox: usvg::Rect,
) -> Option<usvg::Rect> {
    let mut current = Some(node.id());
    while let Some(id) = current {
        let ancestor = doc.get_node(id)?;
        let elem = ancestor.element_data()?;
        if *elem.namespace() != ns!(svg) {
            break;
        }
        let key = elem
            .attr(local_name!("id"))
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .or_else(|| host.svg_snapshot_id(ancestor.id()));
        if let Some(key) = key {
            if let Some(usvg::Node::Group(group)) = tree.node_by_id(&key) {
                if let Some(clip) = group.clip_path() {
                    let clip_box = svg_clip_path_bbox(clip)?.transform(group.abs_transform())?;
                    bbox = usvg::Rect::from_ltrb(
                        bbox.left().max(clip_box.left()),
                        bbox.top().max(clip_box.top()),
                        bbox.right().min(clip_box.right()),
                        bbox.bottom().min(clip_box.bottom()),
                    )?;
                }
            }
        }
        if id == host.id() {
            break;
        }
        current = ancestor.parent_id();
    }
    Some(bbox)
}

/// The viewport box of an element drawn inside an SVG host's canvas. `clipped` applies every
/// ancestor `clip-path` (what `intersectionRect` needs); `getBoundingClientRect` does not clip.
fn svg_descendant_rect_for_node(
    doc: &BaseDocument,
    node_id: NodeId,
    transformed: bool,
    clipped: bool,
) -> Option<Rect> {
    let node = doc.get_node(node_id)?;
    let elem = node.element_data()?;
    if *elem.namespace() != ns!(svg) {
        return None;
    }
    let mut host: Option<&Node> = None;
    let mut cur = node.parent_id();
    while let Some(pid) = cur {
        let p = doc.get_node(pid)?;
        let Some(pel) = p.element_data() else { break };
        if *pel.namespace() != ns!(svg) {
            break;
        }
        if pel.svg_image_data().is_some() {
            host = Some(p);
        }
        cur = p.parent_id();
    }
    let host = host?;
    let host_layout = host.final_layout();
    if host_layout.size.width <= 0.0 || host_layout.size.height <= 0.0 {
        return None;
    }
    let data = host.element_data()?.svg_image_data()?;
    let tree = &data.tree;
    let bbox = svg_canvas_bbox(doc, tree, host, node, 0, clipped)?;

    let content_w = host_layout.content_box_width();
    let content_h = host_layout.content_box_height();
    let (fit_x, fit_y, scale_x, scale_y) = if data.viewbox_aspect_ratio().is_none() {
        (0.0f32, 0.0f32, 1.0f32, 1.0f32)
    } else {
        let svg_w = tree.size().width();
        let svg_h = tree.size().height();
        if svg_w <= 0.0 || svg_h <= 0.0 {
            return None;
        }
        let scale = (content_w / svg_w).min(content_h / svg_h);
        let paint_w = svg_w * scale;
        let paint_h = svg_h * scale;
        let position = host.primary_styles()?.get_object_position().clone();
        use style::values::computed::CSSPixelLength;
        let off_x = position
            .horizontal
            .resolve(CSSPixelLength::new(content_w - paint_w))
            .px();
        let off_y = position
            .vertical
            .resolve(CSSPixelLength::new(content_h - paint_h))
            .px();
        (off_x, off_y, scale, scale)
    };

    // Border-box origin of the host in viewport space; the svg's own
    // scroll offset is always zero, so absolute_position needs no add-back.
    let host_abs = doc_position(doc, host);
    let origin_x = host_abs.x + host_layout.padding.left + host_layout.border.left + fit_x;
    let origin_y = host_abs.y + host_layout.padding.top + host_layout.border.top + fit_y;
    let x0 = origin_x + bbox.x() * scale_x;
    let y0 = origin_y + bbox.y() * scale_y;
    let x1 = x0 + bbox.width() * scale_x;
    let y1 = y0 + bbox.height() * scale_y;

    let composed = transformed
        .then(|| composed_transform_for_node(doc, host.id()))
        .flatten();
    let (x0, y0, x1, y1) = match composed {
        Some((composed, scale)) => {
            let local = kurbo::Rect::new(
                (x0 - host_abs.x) as f64 * scale,
                (y0 - host_abs.y) as f64 * scale,
                (x1 - host_abs.x) as f64 * scale,
                (y1 - host_abs.y) as f64 * scale,
            );
            let t = composed.transform_rect_bbox(local);
            (
                (t.x0 / scale) as f32,
                (t.y0 / scale) as f32,
                (t.x1 / scale) as f32,
                (t.y1 / scale) as f32,
            )
        }
        None => (x0, y0, x1, y1),
    };
    Some(Rect::resolved(x0, y0, x1 - x0, y1 - y0))
}

#[wasm_bindgen]
impl DomHandle {
    #[wasm_bindgen(js_name = "setLayoutMode")]
    pub fn set_layout_mode(&self, mode: &str) {
        let new_mode = match mode {
            "off" | "OFF" | "Off" | "none" => LayoutMode::Off,
            _ => LayoutMode::Full,
        };
        let prev = self.layout_mode.get();
        if prev == new_mode {
            return;
        }
        self.layout_mode.set(new_mode);
        if new_mode == LayoutMode::Full {
            self.layout_dirty.set(true);
        }
    }

    #[wasm_bindgen(js_name = "layoutMode")]
    pub fn layout_mode_str(&self) -> &str {
        match self.layout_mode.get() {
            LayoutMode::Full => "full",
            LayoutMode::Off => "off",
        }
    }

    #[wasm_bindgen(js_name = "viewportSize")]
    pub fn viewport_size(&self) -> Vec<u32> {
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return vec![800, 600],
        };
        let v = doc.viewport();
        vec![v.window_size.0, v.window_size.1]
    }

    #[wasm_bindgen(
        js_name = "getBoundingClientRect",
        unchecked_return_type = "KsLayoutRect | null"
    )]
    pub fn get_bounding_client_rect(&self, node_id: u32) -> JsValue {
        if self.layout_mode.get() == LayoutMode::Off {
            return Rect::ZERO.to_js();
        }
        self.ensure_layout();
        let internal_id = self.resolve_node_id(node_id);
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return JsValue::NULL,
        };
        let rect_result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let Some(node) = internal_id.and_then(|id| doc.get_node(id)) else {
                return Rect::ZERO;
            };
            bounding_rect_for_node(&doc, node)
        }));
        let rect = rect_result.unwrap_or(Rect::ZERO);
        rect.to_js()
    }

    /// Per-line content rects for `DOM.getContentQuads`: one rect per line box
    /// for an inline node, and the single border box otherwise.
    #[wasm_bindgen(js_name = "getContentRects", unchecked_return_type = "KsLayoutRect[]")]
    pub fn get_content_rects(&self, node_id: u32) -> JsValue {
        if self.layout_mode.get() == LayoutMode::Off {
            return js_sys::Array::new().into();
        }
        self.ensure_layout();
        let internal_id = self.resolve_node_id(node_id);
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return JsValue::NULL,
        };
        let rects = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let Some(node) = internal_id.and_then(|id| doc.get_node(id)) else {
                return Vec::new();
            };
            if has_layout_data(node) {
                let size = node.final_layout().size;
                if size.width > 0.0 && size.height > 0.0 {
                    return vec![bounding_rect_for_node(&doc, node)];
                }
            }
            inline_line_rects_for_node(&doc, node.id(), true)
                .unwrap_or_else(|| vec![bounding_rect_for_node(&doc, node)])
        }))
        .unwrap_or_default();
        let out = js_sys::Array::new_with_length(rects.len() as u32);
        for (i, rect) in rects.iter().enumerate() {
            out.set(i as u32, rect.to_js());
        }
        out.into()
    }

    /// ResizeObserver's two boxes in one call: `[contentWidth, contentHeight, borderWidth,
    /// borderHeight]` from the layout box, so transforms do not count. A node that generates no
    /// box measures zero. Empty when there is no layout to read, so the caller falls back to its
    /// CSSOM reads. With `resolve` false this reads the last committed layout.
    #[wasm_bindgen(js_name = "resizeObserverBoxes")]
    pub fn resize_observer_boxes(&self, node_id: u32, resolve: bool) -> Vec<f32> {
        if self.layout_mode.get() == LayoutMode::Off {
            return Vec::new();
        }
        if resolve {
            self.ensure_layout();
        }
        let Some(internal_id) = self.resolve_node_id(node_id) else {
            return Vec::new();
        };
        let Ok(doc) = self.doc.try_borrow() else {
            return Vec::new();
        };
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let node = doc.get_node(internal_id)?;
            if !has_layout_data(node) {
                return None;
            }
            if !generates_box(&doc, node) {
                return Some(vec![0.0; 4]);
            }
            let cell_rect = |cell: &Node| Some(layout_box_rect(&doc, cell));
            if let Some(Rect { width, height, .. }) = table_part_rect(&doc, node, cell_rect) {
                return Some(vec![width, height, width, height]);
            }
            let layout = node.final_layout();
            let content_width = (layout.size.width
                - layout.border.left
                - layout.border.right
                - layout.padding.left
                - layout.padding.right)
                .max(0.0);
            let content_height = (layout.size.height
                - layout.border.top
                - layout.border.bottom
                - layout.padding.top
                - layout.padding.bottom)
                .max(0.0);
            Some(vec![
                content_width,
                content_height,
                layout.size.width,
                layout.size.height,
            ])
        }));
        drop(doc);
        result.ok().flatten().unwrap_or_default()
    }

    /// Compute one Intersection Observer geometry result.
    /// Margins are four `[value, is_percent]` pairs in top, right, bottom, left order.
    #[allow(
        clippy::too_many_arguments,
        reason = "The wasm ABI exposes these intersection geometry fields as scalar arguments."
    )]
    #[wasm_bindgen(js_name = "intersectionGeometry")]
    pub fn intersection_geometry(
        &self,
        target_id: u32,
        root_id: i32,
        root_margin: Vec<f32>,
        scroll_margin: Vec<f32>,
        scroll_x: f32,
        scroll_y: f32,
        resolve: bool,
    ) -> Result<String, JsError> {
        if resolve && self.layout_mode.get() != LayoutMode::Off {
            self.ensure_layout();
        }
        let target_internal = self.connected_node_id(target_id);
        let root_internal = (root_id >= 0).then(|| self.connected_node_id(root_id as u32));
        let doc = self
            .doc
            .try_borrow()
            .map_err(|e| JsError::new(&e.to_string()))?;
        let geometry = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let boxed = |id: Option<NodeId>| {
                id.and_then(|id| doc.get_node(id))
                    .map(|node| (node, bounding_rect_for_node(&doc, node)))
                    // `display: contents` and `display: none` generate no box and
                    // so have no intersection geometry.
                    .filter(|(node, rect)| rect.has_box == Some(true) && generates_own_box(node))
            };
            let root = match root_internal {
                None => {
                    let (width, height) = doc.viewport().window_size;
                    Some([
                        scroll_x,
                        scroll_y,
                        scroll_x + width as f32,
                        scroll_y + height as f32,
                    ])
                }
                Some(id) => boxed(id).map(|(node, rect)| {
                    // A table root's root rectangle is its wrapper border box, borders
                    // included, as `getBoundingClientRect` reports it.
                    if is_table_root(node) || overflow_clips(node) == (false, false) {
                        rect_edges(&rect)
                    } else {
                        padding_edges(node, rect_edges(&rect))
                    }
                }),
            };
            let target = boxed(target_internal);
            let Some(root) = root else {
                return IntersectionGeometry {
                    target: target
                        .map(|(_, rect)| GeometryRect::from_rect(&rect, scroll_x, scroll_y))
                        .unwrap_or(GeometryRect::ZERO),
                    root_bounds: None,
                    intersection_rect: GeometryRect::ZERO,
                    is_intersecting: false,
                    intersection_ratio: 0.0,
                };
            };
            let Some((target_node, target)) = target else {
                return IntersectionGeometry {
                    target: GeometryRect::ZERO,
                    root_bounds: Some(GeometryRect::ZERO),
                    intersection_rect: GeometryRect::ZERO,
                    is_intersecting: false,
                    intersection_ratio: 0.0,
                };
            };
            let [top, right, bottom, left] =
                resolve_margins(&root_margin, root[2] - root[0], root[3] - root[1]);
            let mut expanded = [
                root[0] - left,
                root[1] - top,
                root[2] + right,
                root[3] + bottom,
            ];
            let root_bounds = expanded;
            // With no explicit root, the document scroller is the viewport, so its
            // scrollMargin grows the intersection clip rect (not the reported rootBounds).
            if root_internal.flatten().is_none() {
                let [top, right, bottom, left] =
                    resolve_margins(&scroll_margin, root[2] - root[0], root[3] - root[1]);
                expanded = [
                    expanded[0] - left,
                    expanded[1] - top,
                    expanded[2] + right,
                    expanded[3] + bottom,
                ];
            }
            let to_viewport = |[l, t, r, b]: [f32; 4]| {
                GeometryRect::from_edges(l - scroll_x, t - scroll_y, r - scroll_x, b - scroll_y)
            };
            let root_node = root_internal.flatten();
            let intersection = (root_node != Some(target_node.id()))
                .then(|| {
                    clip_to_containing_blocks(
                        &doc,
                        target_node,
                        root_node,
                        &scroll_margin,
                        rect_edges(&target),
                    )
                })
                .flatten()
                .and_then(|clipped| intersect_edges(clipped, expanded));
            let target_area = target.width * target.height;
            IntersectionGeometry {
                target: GeometryRect::from_rect(&target, scroll_x, scroll_y),
                root_bounds: Some(to_viewport(root_bounds)),
                intersection_rect: intersection.map_or(GeometryRect::ZERO, to_viewport),
                is_intersecting: intersection.is_some(),
                intersection_ratio: match intersection {
                    None => 0.0,
                    Some(_) if target_area <= 0.0 => 1.0,
                    Some([l, t, r, b]) => ((r - l) * (b - t) / target_area).min(1.0),
                },
            }
        }));
        drop(doc);
        let geometry = geometry.map_err(|_| JsError::new("intersection geometry panicked"))?;
        serde_json::to_string(&geometry).map_err(|e| JsError::new(&e.to_string()))
    }

    #[wasm_bindgen(
        js_name = "offsetMetrics",
        unchecked_return_type = "KsOffsetMetrics | null"
    )]
    pub fn offset_metrics(&self, node_id: u32) -> JsValue {
        match self.offset_metrics_for(node_id) {
            Some(metrics) => js_offset_metrics(
                metrics.parent,
                metrics.top,
                metrics.left,
                metrics.width,
                metrics.height,
            ),
            None => JsValue::NULL,
        }
    }
}

impl DomHandle {
    /// [`offset_metrics`](Self::offset_metrics) without the JS serialization, which host tests
    /// cannot build.
    pub(crate) fn offset_metrics_for(&self, node_id: u32) -> Option<OffsetMetrics> {
        use style::properties::generated::longhands::position::computed_value::T as Position;
        if self.layout_mode.get() == LayoutMode::Off {
            return None;
        }
        self.ensure_layout();
        let internal_id = self.resolve_node_id(node_id);
        let doc = self.doc.try_borrow().ok()?;
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let node = doc.get_node(internal_id?)?;
            let root_element_id = doc.root_element().id();

            let local_name =
                |n: &Node| -> Option<String> { n.element_data().map(|e| e.name.local.to_string()) };
            let no_box = |d: ::style::values::specified::box_::Display| {
                use style::values::specified::box_::{DisplayInside, DisplayOutside};
                d.outside() == DisplayOutside::None && d.inside() == DisplayInside::None
            };
            let has_layout_box = |id: NodeId| -> bool {
                let mut cur = Some(id);
                for _ in 0..4096 {
                    let Some(cid) = cur else { break };
                    let Some(n) = doc.get_node(cid) else {
                        return false;
                    };
                    if n.is_element() && no_box(n.display_constructed_as()) {
                        return false;
                    }
                    // The flat tree decides what renders: a slotted node is
                    // hidden when its slot or a shadow-tree ancestor has no box.
                    cur = flat_tree_parent(doc.as_ref(), n);
                }
                true
            };

            let own_position = node
                .primary_styles()
                .map(|s| *s.get_box().get_position())
                .unwrap_or(Position::Static);
            let own_name = local_name(node).unwrap_or_default();

            let display_none = node.primary_styles().map(|s| {
                use style::values::specified::box_::DisplayOutside;
                s.clone_display().outside() == DisplayOutside::None
            });
            let self_boxless = display_none.unwrap_or(true);

            if !node.is_element() || display_none == Some(true) || !has_layout_box(node.id()) {
                return Some(OffsetMetrics {
                    parent: -1.0,
                    top: 0.0,
                    left: 0.0,
                    width: 0.0,
                    height: 0.0,
                });
            }
            let (width, height) = untransformed_size_for_node(&doc, node);
            let (width, height) = (width as f64, height as f64);
            // Styles cannot be read mid-measure, where the element still has the box it had:
            // it keeps its size, as the rect path gives it, and only its offsets are unknown.
            if self_boxless || own_name == "body" || node.id() == root_element_id {
                return Some(OffsetMetrics {
                    parent: -1.0,
                    top: 0.0,
                    left: 0.0,
                    width,
                    height,
                });
            }

            let generates_box = |p: &Node| -> bool {
                use style::values::specified::box_::DisplayOutside;
                p.primary_styles()
                    .map(|s| s.clone_display().outside() != DisplayOutside::None)
                    .unwrap_or(false)
            };
            // A fixed box's offsetParent is its nearest ancestor that establishes its
            // containing block; `position: relative` alone does not.
            // <https://www.w3.org/TR/css-position-3/#fixed-cb>,
            // <https://github.com/w3c/csswg-drafts/issues/12352>.
            let is_fixed_offset_parent = |p: &Node| -> bool {
                if !p.is_element() || !generates_box(p) {
                    return false;
                }
                let Some(styles) = p.primary_styles() else {
                    return false;
                };
                // `display: contents` generates no box, so it is never an offsetParent.
                !styles.clone_display().is_contents() && establishes_fixed_containing_block(&styles)
            };
            // The node's shadow-including ancestors, so each candidate is a set
            // lookup instead of a walk to the root.
            let mut ancestors = HashSet::new();
            let mut cur = node.parent_id();
            for _ in 0..4096 {
                let Some(id) = cur else { break };
                ancestors.insert(id);
                // Cross a shadow root to its host, but stay on the DOM parent
                // chain elsewhere: a slotted node's shadow-tree slot is not an
                // offsetParent.
                cur = doc
                    .get_node(id)
                    .and_then(|n| n.parent_id().or_else(|| flat_tree_parent(doc.as_ref(), n)));
            }
            // CSSOM View's offsetParent walk follows the flat tree: a slotted
            // node's ancestors are its slot's ancestors, not its light parent's.
            let offset_parent: Option<NodeId> = {
                let mut found = None;
                let is_fixed = own_position == Position::Fixed;
                let mut need_fixed_cb = is_fixed;
                let mut cur = flat_tree_parent(doc.as_ref(), node);
                for _ in 0..4096 {
                    let Some(pid) = cur else { break };
                    let Some(p) = doc.get_node(pid) else { break };
                    if p.is_element() && generates_box(p) {
                        let p_pos = p
                            .primary_styles()
                            .map(|s| *s.get_box().get_position())
                            .unwrap_or(Position::Static);
                        let p_is_ancestor = ancestors.contains(&pid);
                        if need_fixed_cb {
                            if !is_fixed_offset_parent(p) {
                                cur = flat_tree_parent(doc.as_ref(), p);
                                continue;
                            }
                            if p_is_ancestor {
                                found = Some(pid);
                                break;
                            }
                            // The containing block is inside the shadow tree,
                            // which CSSOM excludes from offsetParent. Only a
                            // fixed ancestor continues that chain.
                            need_fixed_cb = p_pos == Position::Fixed;
                        } else if p_is_ancestor {
                            let p_name = local_name(p).unwrap_or_default();
                            let table_part = own_position == Position::Static
                                && matches!(p_name.as_str(), "td" | "th" | "table");
                            if p_pos != Position::Static || p_name == "body" || table_part {
                                found = Some(pid);
                                break;
                            }
                        } else if p_pos == Position::Fixed {
                            // Slotted inside a shadow-tree fixed box: keep
                            // climbing for a fixed containing block that is
                            // also a shadow-including ancestor.
                            need_fixed_cb = true;
                        }
                    }
                    cur = flat_tree_parent(doc.as_ref(), p);
                }
                found
            };

            let viewport_pos = |id: NodeId| -> Option<(f32, f32)> {
                let n = doc.get_node(id)?;
                let cell_rect = |cell: &Node| Some(layout_box_rect(&doc, cell));
                if let Some(r) = table_part_rect(&doc, n, cell_rect) {
                    return Some((r.x, r.y));
                }
                let size = n.final_layout().size;
                if (size.width <= 0.0 || size.height <= 0.0) && id != root_element_id {
                    if let Some(r) = inline_aware_rect_for_node(&doc, id, false) {
                        return Some((r.x, r.y));
                    }
                }
                let raw = doc_position(&doc, n);
                Some((
                    raw.x + n.scroll_offset().x as f32,
                    raw.y + n.scroll_offset().y as f32,
                ))
            };

            let (node_x, node_y) = viewport_pos(node.id())?;
            let Some(op_id) = offset_parent else {
                return Some(OffsetMetrics {
                    parent: -1.0,
                    top: node_y as f64,
                    left: node_x as f64,
                    width,
                    height,
                });
            };
            let (op_x, op_y) = viewport_pos(op_id)?;
            let op = doc.get_node(op_id)?;
            let op_is_body = local_name(op).as_deref() == Some("body");
            let stop_id = if op_is_body { root_element_id } else { op_id };

            let mut scroll_x = 0.0f32;
            let mut scroll_y = 0.0f32;
            let mut cur = node.containing_block();
            let mut hops = 0;
            while let Some(cid) = cur {
                let Some(n) = doc.get_node(cid) else { break };
                scroll_x += n.scroll_offset().x as f32;
                scroll_y += n.scroll_offset().y as f32;
                if cid == stop_id {
                    break;
                }
                // The offsetParent came off the DOM parent chain; if it
                // isn't on the containing-block chain (fixed boxes), stop.
                if cid == root_element_id {
                    scroll_x = 0.0;
                    scroll_y = 0.0;
                    break;
                }
                hops += 1;
                if hops > 4096 {
                    break;
                }
                cur = n.containing_block();
            }

            if op_is_body {
                return Some(OffsetMetrics {
                    parent: f64::from(self.external_node_id(op_id)),
                    top: (node_y + scroll_y) as f64,
                    left: (node_x + scroll_x) as f64,
                    width,
                    height,
                });
            }
            // `op_x`/`op_y` are the offsetParent's border-box origin; CSSOM View measures
            // from its padding edge (one border inside). Exception: a <table> offsetParent's
            // own border is outside its table-box origin (clientLeft/Top are 0), so
            // descendants are measured from its border-box origin without subtracting border.
            let (padding_x, padding_y) = if is_table_root(op) {
                (op_x, op_y)
            } else {
                let border = op.final_layout().border;
                (op_x + border.left, op_y + border.top)
            };
            Some(OffsetMetrics {
                parent: f64::from(self.external_node_id(op_id)),
                top: (node_y - padding_y + scroll_y) as f64,
                left: (node_x - padding_x + scroll_x) as f64,
                width,
                height,
            })
        }));
        result.unwrap_or(None)
    }
}

#[wasm_bindgen]
impl DomHandle {
    #[wasm_bindgen(js_name = "setViewport")]
    pub fn set_viewport(&self, width: u32, height: u32) {
        use blitz_traits::shell::Viewport;
        let mut doc = match self.doc.try_borrow_mut() {
            Ok(d) => d,
            Err(_) => return,
        };
        let current = doc.viewport();
        if current.window_size.0 == width && current.window_size.1 == height {
            return;
        }
        let width_changed = current.window_size.0 != width;
        doc.set_viewport(Viewport::new(width, height, 1.0, emulated_color_scheme()));
        if width_changed {
            doc.as_mut().refresh_responsive_images();
            self.drain_document_messages(doc.as_mut());
        }
        self.layout_dirty.set(true);
    }
}
