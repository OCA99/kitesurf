// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Computes sticky offsets from scroll containers, viewport overflow, and inset constraints.

use std::collections::HashMap;

use blitz_dom::CopyStyleGetters as _;
use blitz_dom::{BaseDocument, Node, NodeId};
use style::properties::generated::longhands::direction::computed_value::T as Direction;
use style::properties::generated::longhands::overflow_y::computed_value::T as Overflow;
use style::properties::generated::longhands::position::computed_value::T as Position;
use style::values::computed::Inset;
use style::values::computed::Margin;
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::layout::geometry::{Rect, doc_position, layout_box_rect, table_part_rect};

const MAX_STICKY_ANCESTOR_DEPTH: usize = 4096;

#[derive(Clone, Copy, Default)]
pub(crate) struct PageScroll {
    pub x: f32,
    pub y: f32,
}

fn inset_px(inset: &Inset, scrollport_px: f32) -> Option<f32> {
    match inset {
        Inset::Auto => None,
        Inset::LengthPercentage(lp) => Some(
            lp.to_used_value(app_units::Au::from_f32_px(scrollport_px))
                .to_f32_px(),
        ),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Axis {
    X,
    Y,
}

#[derive(Clone, Copy)]
struct AxisRange {
    start: f32,
    end: f32,
}

fn overflow_propagates_to_viewport(doc: &BaseDocument, id: NodeId) -> bool {
    let Some(root) = doc.try_root_element() else {
        return false;
    };
    if root.id() == id {
        return true;
    }
    let Some(node) = doc.get_node(id) else {
        return false;
    };
    let is_body = node
        .element_data()
        .is_some_and(|e| e.name.local == blitz_dom::local_name!("body"));
    if !is_body || node.parent_id() != Some(root.id()) {
        return false;
    }
    root.primary_styles().is_some_and(|s| {
        let b = s.get_box();
        b.overflow_x == Overflow::Visible && b.overflow_y == Overflow::Visible
    })
}

fn is_scroll_container(doc: &BaseDocument, id: NodeId, axis: Axis) -> bool {
    if overflow_propagates_to_viewport(doc, id) {
        return false;
    }
    let Some(node) = doc.get_node(id) else {
        return false;
    };
    let Some(styles) = node.primary_styles() else {
        return false;
    };
    let o = match axis {
        Axis::X => styles.get_box().overflow_x,
        Axis::Y => styles.get_box().overflow_y,
    };
    matches!(o, Overflow::Scroll | Overflow::Auto | Overflow::Hidden)
}

fn scrollport_of(doc: &BaseDocument, id: NodeId, axis: Axis) -> (Option<NodeId>, bool) {
    let mut fixed_context = false;
    let mut cur = doc.get_node(id).and_then(|n| n.containing_block());
    while let Some(parent) = cur {
        if is_scroll_container(doc, parent, axis) {
            return (Some(parent), fixed_context);
        }
        if let Some(styles) = doc.get_node(parent).and_then(|n| n.primary_styles()) {
            if *styles.get_box().get_position() == Position::Fixed {
                fixed_context = true;
            }
        }
        cur = doc.get_node(parent).and_then(|n| n.containing_block());
    }
    (None, fixed_context)
}

fn used_margin(style_margin: &Margin, laid_out: f32) -> f32 {
    match style_margin {
        Margin::Auto => 0.0,
        _ => laid_out,
    }
}

fn laid_out_pos(doc: &BaseDocument, id: NodeId) -> Option<(f32, f32)> {
    let node = doc.get_node(id)?;
    // doc_position subtracts every ancestor's scroll offset AND the
    // node's own, but a box doesn't move when it scrolls its own content.
    // Paint draws the box at this same position, so the pin is derived from it.
    let abs = doc_position(doc, node);
    Some((
        abs.x + node.scroll_offset().x as f32,
        abs.y + node.scroll_offset().y as f32,
    ))
}

fn inside_of(node: &Node) -> Option<DisplayInside> {
    node.primary_styles()
        .map(|styles| styles.clone_display().inside())
}

fn is_table_row_or_group(inside: Option<DisplayInside>) -> bool {
    matches!(
        inside,
        Some(
            DisplayInside::TableRow
                | DisplayInside::TableRowGroup
                | DisplayInside::TableHeaderGroup
                | DisplayInside::TableFooterGroup
        )
    )
}

fn is_table_row_group(inside: Option<DisplayInside>) -> bool {
    matches!(
        inside,
        Some(
            DisplayInside::TableRowGroup
                | DisplayInside::TableHeaderGroup
                | DisplayInside::TableFooterGroup
        )
    )
}

/// Table row and row-group bounds computed once per sticky pass, keyed by node id. Every
/// sticky row in a group needs the same union of its cells, so caching the unpinned rect
/// keeps `apply_sticky_offsets` from rescanning the table for each one.
type TablePartCache = HashMap<NodeId, (f32, f32, f32, f32)>;

/// A row or row group has no box of its own, so its rect is the union of its cells. A sticky
/// cell has already shifted its own box; take that pin back out to keep the containing block
/// at its static position.
fn unpinned_table_part_rect(
    doc: &BaseDocument,
    node: &Node,
    cache: &mut TablePartCache,
) -> Option<Rect> {
    if let Some(&(x, y, width, height)) = cache.get(&node.id()) {
        return Some(Rect::resolved(x, y, width, height));
    }
    let rect = table_part_rect(doc, node, |cell| {
        let mut rect = layout_box_rect(doc, cell);
        let pin = cell.pin_offset();
        rect.x -= pin.x;
        rect.y -= pin.y;
        Some(rect)
    })?;
    cache.insert(node.id(), (rect.x, rect.y, rect.width, rect.height));
    Some(rect)
}

fn nearest_ancestor_inside(
    doc: &BaseDocument,
    id: NodeId,
    predicate: impl Fn(DisplayInside) -> bool,
) -> Option<NodeId> {
    let mut current = doc.get_node(id).and_then(|node| node.parent_id());
    while let Some(parent) = current {
        let node = doc.get_node(parent)?;
        if inside_of(node).is_some_and(&predicate) {
            return Some(parent);
        }
        current = node.parent_id();
    }
    None
}

/// A sticky row or row group has no box to shift, so its cells carry the pin.
fn table_cell_descendants(doc: &BaseDocument, id: NodeId) -> Vec<NodeId> {
    let mut cells = Vec::new();
    let mut stack = vec![id];
    while let Some(current) = stack.pop() {
        let Some(node) = doc.get_node(current) else {
            continue;
        };
        if inside_of(node) == Some(DisplayInside::TableCell) {
            cells.push(current);
            continue;
        }
        for child in node.children().iter() {
            stack.push(child);
        }
    }
    cells
}

/// Sets the pin on the boxes that carry it: the node itself, or its cells when
/// a sticky row or row group has no box of its own.
fn set_pin(doc: &mut BaseDocument, id: NodeId, x: f32, y: f32, moved: &mut Vec<NodeId>) {
    let inside = doc.get_node(id).and_then(inside_of);
    let targets = if is_table_row_or_group(inside) {
        table_cell_descendants(doc, id)
    } else {
        vec![id]
    };
    for target in targets {
        if let Some(node) = doc.get_node_mut(target) {
            if node.set_pin_offset(x, y) {
                moved.push(target);
            }
        }
    }
}

fn inline_fragment_rect(doc: &BaseDocument, node: &Node) -> Option<Rect> {
    let mut fragments = node.inline_fragment_boxes()?;
    let fragment = fragments.next()?;
    let inline_root = node.inline_root_ancestor()?;
    let origin = doc_position(doc, inline_root);
    Some(Rect::resolved(
        origin.x + fragment.left,
        origin.y + fragment.top,
        fragment.right - fragment.left,
        fragment.bottom - fragment.top,
    ))
}

fn content_box_rect(doc: &BaseDocument, node: &Node) -> Rect {
    let rect = layout_box_rect(doc, node);
    let border = node.final_layout().border;
    let padding = node.final_layout().padding;
    let left = border.left + padding.left;
    let top = border.top + padding.top;
    Rect::resolved(
        rect.x + left,
        rect.y + top,
        (rect.width - left - border.right - padding.right).max(0.0),
        (rect.height - top - border.bottom - padding.bottom).max(0.0),
    )
}

fn table_containing_block_rect(
    doc: &BaseDocument,
    id: NodeId,
    cache: &mut TablePartCache,
) -> Option<Rect> {
    let node = doc.get_node(id)?;
    if inside_of(node) == Some(DisplayInside::TableCell) {
        let table = nearest_ancestor_inside(doc, id, |inside| inside == DisplayInside::Table)?;
        return Some(content_box_rect(doc, doc.get_node(table)?));
    }
    if inside_of(node) == Some(DisplayInside::TableRow) {
        if let Some(group) =
            nearest_ancestor_inside(doc, id, |inside| is_table_row_group(Some(inside)))
        {
            return unpinned_table_part_rect(doc, doc.get_node(group)?, cache);
        }
        let table = nearest_ancestor_inside(doc, id, |inside| inside == DisplayInside::Table)?;
        return Some(content_box_rect(doc, doc.get_node(table)?));
    }
    if is_table_row_group(inside_of(node)) {
        let table = nearest_ancestor_inside(doc, id, |inside| inside == DisplayInside::Table)?;
        return Some(content_box_rect(doc, doc.get_node(table)?));
    }
    None
}

pub(crate) fn reset_departed_pins(
    doc: &mut BaseDocument,
    previous: &mut Vec<NodeId>,
    current: &[NodeId],
) {
    let mut moved = Vec::new();
    for id in previous.drain(..) {
        if current.contains(&id) {
            continue;
        }
        set_pin(doc, id, 0.0, 0.0, &mut moved);
    }
    doc.note_boxes_moved(&moved);
    previous.extend_from_slice(current);
}

/// Whether `node` computes `position: sticky`.
fn is_sticky(node: &Node) -> bool {
    node.primary_styles()
        .is_some_and(|styles| *styles.get_box().get_position() == Position::Sticky)
}

/// Sorts sticky ids by containing-block depth, the order their offsets are applied in.
fn sort_by_depth(doc: &BaseDocument, mut ids: Vec<NodeId>) -> Vec<NodeId> {
    let depth = |mut id: NodeId| -> usize {
        let mut d = 0;
        while let Some(p) = doc.get_node(id).and_then(|n| n.containing_block()) {
            d += 1;
            id = p;
            if d > MAX_STICKY_ANCESTOR_DEPTH {
                break;
            }
        }
        d
    };
    ids.sort_by_key(|&id| depth(id));
    ids
}

/// Collects the document's sticky nodes in containing-block depth order, normalizing the
/// document's sticky candidate cache in place.
pub(crate) fn collect_sticky_nodes(doc: &BaseDocument) -> Vec<NodeId> {
    let ids = doc.tree().collect_sticky_candidates(is_sticky);
    if ids.is_empty() {
        return ids;
    }
    sort_by_depth(doc, ids)
}

fn axis_shift(
    static_pos: f32,
    size: f32,
    start_inset: Option<f32>,
    mut end_inset: Option<f32>,
    port: AxisRange,
    cb_range: AxisRange,
    end_first: bool,
) -> f32 {
    let port_start = port.start;
    let port_end = port.end;
    let mut start_inset = start_inset;
    if let (Some(s), Some(e)) = (start_inset, end_inset) {
        let port_size = port_end - port_start;
        if port_size - s - e < size {
            if end_first {
                start_inset = Some((port_size - e - size).min(s));
            } else {
                end_inset = Some((port_size - s - size).min(e));
            }
        }
    }
    let pin_start = |shift: &mut f32| {
        if let Some(start) = start_inset {
            *shift = (port_start + start - static_pos).max(0.0);
        }
    };
    let pin_end = |shift: &mut f32| {
        if let Some(end) = end_inset {
            *shift = (port_end - end - (static_pos + size)).min(0.0);
        }
    };
    let mut shift = 0.0f32;
    if end_first {
        pin_end(&mut shift);
        if shift == 0.0 {
            pin_start(&mut shift);
        }
    } else {
        pin_start(&mut shift);
        if shift == 0.0 {
            pin_end(&mut shift);
        }
    }
    let max_down = cb_range.end - (static_pos + size);
    let max_up = cb_range.start - static_pos;
    shift.clamp(max_up.min(0.0), max_down.max(0.0))
}

pub(crate) fn apply_sticky_offsets(
    doc: &mut BaseDocument,
    sticky_ids: &[NodeId],
    page_scroll: PageScroll,
    insets_out: &mut std::collections::HashMap<NodeId, [Option<f32>; 4]>,
) {
    if sticky_ids.is_empty() {
        return;
    }

    let mut moved = Vec::new();
    let mut table_parts = TablePartCache::new();
    for &id in sticky_ids {
        let Some(computed) = compute_shift(doc, id, page_scroll, &mut table_parts) else {
            continue;
        };
        insets_out.insert(id, computed.insets);
        set_pin(doc, id, computed.shift_x, computed.shift_y, &mut moved);
    }
    doc.note_boxes_moved(&moved);
}

struct StickyShift {
    shift_x: f32,
    shift_y: f32,
    insets: [Option<f32>; 4],
}

fn compute_shift(
    doc: &BaseDocument,
    id: NodeId,
    page_scroll: PageScroll,
    table_parts: &mut TablePartCache,
) -> Option<StickyShift> {
    {
        let node = doc.get_node(id)?;
        let styles = node.primary_styles()?;
        let rtl = node
            .layout_parent_id()
            .and_then(|p| doc.get_node(p))
            .and_then(|p| p.primary_styles())
            .map(|s| s.clone_direction())
            .unwrap_or_else(|| styles.clone_direction())
            == Direction::Rtl;
        let pos = styles.get_position();
        let style_margin = styles.get_margin();
        let display = styles.clone_display();
        let inside = display.inside();
        let laid_margin = node.final_layout().margin;
        let margin = (
            used_margin(&style_margin.margin_left, laid_margin.left),
            used_margin(&style_margin.margin_top, laid_margin.top),
            used_margin(&style_margin.margin_right, laid_margin.right),
            used_margin(&style_margin.margin_bottom, laid_margin.bottom),
        );

        // Rows and row groups have no box of their own, and an inline's box is its fragments.
        // Their static rect comes from the table part or the inline layout, not `final_layout`.
        let (size, static_x, static_y) = if is_table_row_or_group(Some(inside)) {
            let rect = unpinned_table_part_rect(doc, node, table_parts)?;
            (
                taffy::Size {
                    width: rect.width,
                    height: rect.height,
                },
                rect.x,
                rect.y,
            )
        } else if display.outside() == DisplayOutside::Inline && inside == DisplayInside::Flow {
            let rect = inline_fragment_rect(doc, node)?;
            (
                taffy::Size {
                    width: rect.width,
                    height: rect.height,
                },
                rect.x,
                rect.y,
            )
        } else {
            let (laid_x, laid_y) = laid_out_pos(doc, id)?;
            // Remove the prior absolute pin before recomputing from layout position.
            let pinned = node.pin_offset();
            (
                node.final_layout().size,
                laid_x - pinned.x,
                laid_y - pinned.y,
            )
        };

        let port_rect = |axis: Axis| -> Option<(f32, f32, f32, f32)> {
            let (port_node, fixed_context) = scrollport_of(doc, id, axis);
            match port_node {
                Some(port) => {
                    let p = doc.get_node(port)?;
                    let abs = doc_position(doc, p);
                    let border = p.final_layout().border;
                    let padding = p.final_layout().padding;
                    // The sticky view rectangle is the scroller's content box: ancestor padding
                    // offsets a stuck box just as it offsets the content it wraps.
                    let left = abs.x + p.scroll_offset().x as f32 + border.left + padding.left;
                    let top = abs.y + p.scroll_offset().y as f32 + border.top + padding.top;
                    let w = (p.final_layout().size.width
                        - border.left
                        - border.right
                        - padding.left
                        - padding.right)
                        .max(0.0);
                    let h = (p.final_layout().size.height
                        - border.top
                        - border.bottom
                        - padding.top
                        - padding.bottom)
                        .max(0.0);
                    Some((left, top, left + w, top + h))
                }
                None => {
                    let v = doc.viewport();
                    let w = v.window_size.0 as f32 / v.scale();
                    let h = v.window_size.1 as f32 / v.scale();
                    let (sx, sy) = if fixed_context {
                        (0.0, 0.0)
                    } else {
                        (page_scroll.x, page_scroll.y)
                    };
                    Some((sx, sy, sx + w, sy + h))
                }
            }
        };
        let (port_l, _, port_r, _) = port_rect(Axis::X)?;
        let (_, port_t, _, port_b) = port_rect(Axis::Y)?;

        let top = inset_px(&pos.top, port_b - port_t);
        let bottom = inset_px(&pos.bottom, port_b - port_t);
        let left = inset_px(&pos.left, port_r - port_l);
        let right = inset_px(&pos.right, port_r - port_l);

        // A cell is bounded by the table and a row by its row group. The layout parent of
        // either is not necessarily that box: rows have no box of their own.
        let table_cb = table_containing_block_rect(doc, id, table_parts).map(|rect| {
            (
                AxisRange {
                    start: rect.x + margin.0,
                    end: rect.x + rect.width - margin.2,
                },
                AxisRange {
                    start: rect.y + margin.1,
                    end: rect.y + rect.height - margin.3,
                },
            )
        });
        let cb = table_cb.unwrap_or_else(|| {
            node.layout_parent_id()
                .and_then(|p| {
                    let pid = p;
                    doc.get_node(p).map(|p| (pid, p))
                })
                .map(|(pid, p)| {
                    // The children's coordinate frame is the SCROLLED content:
                    // doc_position already subtracts p's own scroll, keep it.
                    let abs = doc_position(doc, p);
                    let (px, py) = (abs.x, abs.y);
                    let l = p.final_layout().border;
                    let pad = p.final_layout().padding;
                    let client_w = (p.final_layout().size.width - l.left - l.right).max(0.0);
                    let client_h = (p.final_layout().size.height - l.top - l.bottom).max(0.0);
                    let mut content_w = (client_w - pad.left - pad.right).max(0.0);
                    let mut content_h = (client_h - pad.top - pad.bottom).max(0.0);
                    if is_scroll_container(doc, pid, Axis::X) {
                        let scrollable =
                            client_w + p.final_layout().scroll_width() - pad.left - pad.right;
                        content_w = content_w.max(scrollable);
                    }
                    if is_scroll_container(doc, pid, Axis::Y) {
                        let scrollable =
                            client_h + p.final_layout().scroll_height() - pad.top - pad.bottom;
                        content_h = content_h.max(scrollable);
                    }
                    let content_l = px + l.left + pad.left;
                    let content_t = py + l.top + pad.top;
                    (
                        AxisRange {
                            start: content_l + margin.0,
                            end: content_l + content_w - margin.2,
                        },
                        AxisRange {
                            start: content_t + margin.1,
                            end: content_t + content_h - margin.3,
                        },
                    )
                })
                .unwrap_or((
                    AxisRange {
                        start: f32::MIN,
                        end: f32::MAX,
                    },
                    AxisRange {
                        start: f32::MIN,
                        end: f32::MAX,
                    },
                ))
        });

        let shift_x = axis_shift(
            static_x,
            size.width,
            left,
            right,
            AxisRange {
                start: port_l,
                end: port_r,
            },
            cb.0,
            rtl,
        );
        let shift_y = axis_shift(
            static_y,
            size.height,
            top,
            bottom,
            AxisRange {
                start: port_t,
                end: port_b,
            },
            cb.1,
            false,
        );
        Some(StickyShift {
            shift_x,
            shift_y,
            insets: [top, right, bottom, left],
        })
    }
}
