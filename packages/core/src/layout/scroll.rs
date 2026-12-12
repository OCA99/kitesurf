// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Scroll containers, scroll offsets, and sticky positioning.

use blitz_dom::CopyStyleGetters as _;
use std::panic;

use blitz_dom::{BaseDocument, Node, local_name};
use blitz_traits::NodeId;
use kurbo::{Affine, Rect};
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::DomHandle;
use crate::dom::tree::{generates_box, has_layout_data};

pub(crate) fn overflow_clips(node: &Node) -> (bool, bool) {
    use ::style::values::computed::Overflow;
    node.primary_styles().map_or((false, false), |styles| {
        (
            styles.clone_overflow_x() != Overflow::Visible,
            styles.clone_overflow_y() != Overflow::Visible,
        )
    })
}

pub(crate) fn is_scroll_container(node: &Node) -> bool {
    use ::style::values::computed::Overflow;
    node.primary_styles().is_some_and(|styles| {
        [styles.clone_overflow_x(), styles.clone_overflow_y()]
            .iter()
            .any(|o| matches!(o, Overflow::Hidden | Overflow::Scroll | Overflow::Auto))
    })
}

fn is_user_scrollable_overflow(overflow: ::style::values::computed::Overflow) -> bool {
    use ::style::values::computed::Overflow;
    matches!(overflow, Overflow::Scroll | Overflow::Auto)
}

fn is_user_scroll_container(node: &Node) -> bool {
    node.primary_styles().is_some_and(|styles| {
        is_user_scrollable_overflow(styles.clone_overflow_x())
            || is_user_scrollable_overflow(styles.clone_overflow_y())
    })
}

fn is_fixed_position(node: &Node) -> bool {
    use ::style::properties::generated::longhands::position::computed_value::T as Position;
    node.primary_styles()
        .is_some_and(|styles| *styles.get_box().get_position() == Position::Fixed)
}

fn for_each_overflow_child(node: &Node, mut f: impl FnMut(NodeId)) {
    if let Some(children) = node.layout_children().as_ref() {
        for &child_id in children.iter() {
            if !node.with(child_id).is_out_of_flow() {
                f(child_id);
            }
        }
    }
    if let Some(hoisted) = node.hoisted_children().as_ref() {
        for &child_id in hoisted.iter() {
            if !is_fixed_position(node.with(child_id)) {
                f(child_id);
            }
        }
    }
    for pseudo in [node.before(), node.after()].into_iter().flatten() {
        if !node.with(pseudo).is_out_of_flow() {
            f(pseudo);
        }
    }
}

fn effective_overflow_clips(doc: &BaseDocument, node: &Node) -> (bool, bool) {
    // CSS Overflow 3 §3.3: when <body>'s overflow propagates to the viewport,
    // <body> itself does not establish a scroll container or clip document scroll.
    if doc.propagates_overflow_to_viewport(node.id()) {
        return (false, false);
    }
    // CSS Contain 2: layout or paint containment confines a box's scrollable
    // overflow to its border box, which is how Taffy scores its contribution.
    use ::style::values::computed::Contain;
    if node.primary_styles().is_some_and(|styles| {
        styles
            .clone_contain()
            .intersects(Contain::LAYOUT | Contain::PAINT)
    }) {
        return (true, true);
    }
    overflow_clips(node)
}

fn is_rtl(node: &Node) -> bool {
    use ::style::properties::generated::longhands::direction::computed_value::T as Direction;
    node.primary_styles()
        .is_some_and(|styles| styles.clone_direction() == Direction::Rtl)
}

// Compute a child's transformed scrollable overflow end in parent padding-box logical space
// (inline mirrored for RTL, block), returning `((right, bottom), has_unclipped_transform)` in
// one bottom-up pass without re-scanning subtrees.
// https://drafts.csswg.org/css-overflow-3/#scrollable
fn transformed_child_overflow_end(
    doc: &BaseDocument,
    parent_layout: &taffy::Layout,
    parent_is_rtl: bool,
    child: &Node,
    scale: f64,
) -> ((f32, f32), bool) {
    let layout = child.final_layout();
    let (clip_x, clip_y) = effective_overflow_clips(doc, child);
    let own_transform = child.transform();
    let mut subtree_transformed = own_transform.is_some();
    // Taffy ends a contribution at `max(border-box size, scrollable overflow)`;
    // a clipped axis contributes only the border box.
    let (mut own_right, mut own_bottom) = (layout.size.width, layout.size.height);
    if !(clip_x && clip_y) {
        let ((child_right, child_bottom), child_transformed) =
            transformed_overflow_extent(doc, child.id(), scale);
        let (overflow_right, overflow_bottom) = if child_transformed {
            subtree_transformed = true;
            (child_right, child_bottom)
        } else {
            (
                layout.scrollable_overflow_rect.right(),
                layout.scrollable_overflow_rect.bottom(),
            )
        };
        if !clip_x {
            own_right = own_right.max(overflow_right);
        }
        if !clip_y {
            own_bottom = own_bottom.max(overflow_bottom);
        }
    }
    // The extent runs from the child's inline-start border edge: physically the
    // left edge for RTL.
    let local_left = if is_rtl(child) {
        layout.size.width - own_right
    } else {
        0.0
    };
    // Sticky pin shifts are visual-only; measure overflow from the static layout box.
    let pin = child.pin_offset();
    let Some(t) = own_transform else {
        let static_x = layout.location.x - pin.x;
        let static_y = layout.location.y - pin.y;
        let right = if parent_is_rtl {
            parent_layout.size.width - (static_x + local_left) - parent_layout.border.right
        } else {
            static_x + local_left + own_right - parent_layout.border.left
        };
        let bottom = static_y + own_bottom - parent_layout.border.top;
        return ((right, bottom), subtree_transformed);
    };
    let local = Rect::new(
        local_left as f64 * scale,
        0.0,
        (local_left + own_right) as f64 * scale,
        own_bottom as f64 * scale,
    );
    let translate = Affine::translate((
        (layout.location.x - pin.x) as f64 * scale,
        (layout.location.y - pin.y) as f64 * scale,
    ));
    let bbox = (translate * t).transform_rect_bbox(local);
    let (right, bottom) = if parent_is_rtl {
        (
            parent_layout.size.width as f64 * scale
                - bbox.x0
                - parent_layout.border.right as f64 * scale,
            bbox.y1 - parent_layout.border.top as f64 * scale,
        )
    } else {
        (
            bbox.x1 - parent_layout.border.left as f64 * scale,
            bbox.y1 - parent_layout.border.top as f64 * scale,
        )
    };
    (
        ((right / scale) as f32, (bottom / scale) as f32),
        subtree_transformed,
    )
}

fn transformed_overflow_extent(
    doc: &BaseDocument,
    node_id: NodeId,
    scale: f64,
) -> ((f32, f32), bool) {
    let Some(node) = doc.get_node(node_id) else {
        return ((0.0, 0.0), false);
    };
    let layout = node.final_layout();
    let scroll_container = is_scroll_container(node);
    // An inline root's text extent is absent from `layout_children` (which holds
    // only atomic inline boxes), so seed from Taffy's unclipped extent for inline
    // roots. Block containers rebuild from their transformed children because a
    // transform can move a child back inside the scroll origin.
    let (mut max_right, mut max_bottom) = if node.flags.is_inline_root() {
        (
            layout.scrollable_overflow_rect.right(),
            layout.scrollable_overflow_rect.bottom(),
        )
    } else {
        (0.0, 0.0)
    };
    let mut has_transform = false;
    let parent_is_rtl = is_rtl(node);
    for_each_overflow_child(node, |child_id| {
        if let Some(child) = doc.get_node(child_id) {
            let ((right, bottom), child_has_transform) =
                transformed_child_overflow_end(doc, &layout, parent_is_rtl, child, scale);
            has_transform |= child_has_transform;
            max_right = max_right.max(right);
            max_bottom = max_bottom.max(bottom);
        }
    });
    if !has_transform {
        return ((0.0, 0.0), false);
    }
    // A scroll container's own end padding is part of its scrollable overflow
    // region; an inline root's extent already includes its padding.
    if scroll_container && !node.flags.is_inline_root() {
        max_right += if parent_is_rtl {
            layout.padding.left
        } else {
            layout.padding.right
        };
        max_bottom += layout.padding.bottom;
    }
    ((max_right, max_bottom), true)
}

fn node_scroll_excess(doc: &BaseDocument, node: &Node, scale: f64) -> (f32, f32) {
    let layout = node.final_layout();
    let ((right, bottom), has_transform) = transformed_overflow_extent(doc, node.id(), scale);
    if !has_transform {
        return (layout.scroll_width(), layout.scroll_height());
    }
    // The same reachable extent Taffy derives from `scrollable_overflow_rect`,
    // over the transform-aware overflow rectangle.
    let scrollbar = layout.scrollbar_size;
    (
        (right + scrollbar.width.min(layout.size.width) - layout.size.width
            + layout.border.left
            + layout.border.right)
            .max(0.0),
        (bottom + scrollbar.height.min(layout.size.height) - layout.size.height
            + layout.border.top
            + layout.border.bottom)
            .max(0.0),
    )
}

/// Root viewport scrolling overflow past its client box. The body and
/// root-hoisted abspos children contribute; fixed boxes do not.
fn compute_root_scroll_excess(
    doc: &BaseDocument,
    node: &Node,
    layout: &taffy::Layout,
    scale: f64,
) -> (f32, f32) {
    let mut scroll_width = 0.0_f32;
    let mut scroll_height = 0.0_f32;
    let root_client_width = (layout.size.width - layout.border.left - layout.border.right).max(0.0);
    let root_client_height =
        (layout.size.height - layout.border.top - layout.border.bottom).max(0.0);
    let root = doc.root_element();
    let body_node = root.children().iter().find_map(|child_id| {
        let child = doc.get_node(child_id)?;
        (child
            .element_data()
            .is_some_and(|element| element.name.local == local_name!("body"))
            && !is_fixed_position(child))
        .then_some(child)
    });
    let parent_is_rtl = is_rtl(node);
    let body_id = body_node.map(Node::id);
    if let Some(body) = body_node {
        let ((body_right, body_bottom), _) =
            transformed_child_overflow_end(doc, layout, parent_is_rtl, body, scale);
        scroll_width = (body_right - root_client_width).max(0.0);
        scroll_height = (body_bottom - root_client_height).max(0.0);
    }
    let layout_children = root.layout_children();
    let hoisted_children = root.hoisted_children();
    let root_children = layout_children
        .iter()
        .chain(hoisted_children.iter())
        .flat_map(|children| children.iter());
    for child in root_children.filter_map(|id| doc.get_node(*id)) {
        if Some(child.id()) == body_id || is_fixed_position(child) {
            continue;
        }
        let ((child_right, child_bottom), _) =
            transformed_child_overflow_end(doc, layout, parent_is_rtl, child, scale);
        scroll_width = scroll_width.max(child_right - root_client_width);
        scroll_height = scroll_height.max(child_bottom - root_client_height);
    }
    (scroll_width, scroll_height)
}

// The TypeScript shapes of ScrollInfo and ScrollOffset.
#[wasm_bindgen(typescript_custom_section)]
const TS_SCROLL: &str = r#"
export interface KsScrollInfo {
    scrollTop: number;
    scrollLeft: number;
    scrollWidth: number;
    scrollHeight: number;
    clientWidth: number;
    clientHeight: number;
    clientTop: number;
    clientLeft: number;
    contentWidth: number;
    contentHeight: number;
    hasBox: boolean;
    overflowsX: boolean;
    overflowsY: boolean;
    userScrollableX: boolean;
    userScrollableY: boolean;
    stopScrollChainX: boolean;
    stopScrollChainY: boolean;
}
export interface KsScrollOffset {
    x: number;
    y: number;
}
"#;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScrollInfo {
    scroll_top: f64,
    scroll_left: f64,
    pub(crate) scroll_width: f64,
    pub(crate) scroll_height: f64,
    pub(crate) client_width: f64,
    pub(crate) client_height: f64,
    pub(crate) client_top: f64,
    pub(crate) client_left: f64,
    content_width: f64,
    content_height: f64,
    has_box: bool,
    overflows_x: bool,
    overflows_y: bool,
    user_scrollable_x: bool,
    user_scrollable_y: bool,
    stop_scroll_chain_x: bool,
    stop_scroll_chain_y: bool,
}

#[derive(Serialize)]
pub(crate) struct ScrollOffset {
    x: f64,
    pub(crate) y: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StickyResolve {
    Skip,
    ApplyOnly,
    RescanAndApply,
}

#[wasm_bindgen]
impl DomHandle {
    pub(crate) fn apply_sticky_after_resolve(&self, mode: StickyResolve) {
        let rescan_sticky = match mode {
            StickyResolve::Skip => return,
            StickyResolve::ApplyOnly => false,
            StickyResolve::RescanAndApply => true,
        };
        if !rescan_sticky {
            let empty = self.sticky_nodes.try_borrow().is_ok_and(|n| n.is_empty());
            if empty {
                self.sticky_scroll_dirty.set(false);
                return;
            }
        }
        let mut nodes = match self.sticky_nodes.try_borrow_mut() {
            Ok(n) => n,
            Err(_) => return,
        };
        let mut doc = match self.doc.try_borrow_mut() {
            Ok(d) => d,
            Err(_) => return,
        };
        let mut insets = match self.sticky_insets.try_borrow_mut() {
            Ok(i) => i,
            Err(_) => return,
        };
        let applied = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            if rescan_sticky {
                *nodes = crate::layout::sticky::collect_sticky_nodes(doc.as_ref());
                if let Ok(mut previous) = self.pinned_nodes.try_borrow_mut() {
                    crate::layout::sticky::reset_departed_pins(doc.as_mut(), &mut previous, &nodes);
                }
                insets.retain(|id, _| nodes.contains(id));
                self.sticky_collected.set(true);
            }
            if nodes.is_empty() {
                return;
            }
            crate::layout::sticky::apply_sticky_offsets(
                doc.as_mut(),
                &nodes,
                self.page_scroll.get(),
                &mut insets,
            );
            // Sticky pin offsets move pinned elements without bumping layout_epoch; refresh
            // pinned ink rects while keeping static root_scroll_excess cached.
            if let Ok(mut cache) = self.pinned_rects_cache.try_borrow_mut() {
                *cache = None;
                drop(cache);
            }
        }));
        if applied.is_ok() {
            self.sticky_scroll_dirty.set(false);
        }
        drop(insets);
        drop(doc);
        drop(nodes);
    }

    pub(crate) fn sticky_resolved_insets(&self, id: NodeId) -> Option<[Option<f32>; 4]> {
        self.sticky_insets.try_borrow().ok()?.get(&id).copied()
    }

    #[wasm_bindgen(js_name = "stickyShift")]
    pub fn sticky_shift(&self, node_id: u32) -> Vec<f32> {
        let Some(node_id) = self.resolve_node_id(node_id) else {
            return vec![0.0, 0.0];
        };
        let Ok(doc) = self.doc.try_borrow() else {
            return vec![0.0, 0.0];
        };
        let Some(node) = doc.as_ref().get_node(node_id) else {
            return vec![0.0, 0.0];
        };
        // scrollIntoView subtracts sticky shifts only. Fixed boxes keep
        // no pin_offset: paint cancels the viewport scroll for them.
        use ::style::properties::generated::longhands::position::computed_value::T as Position;
        let sticky = node
            .primary_styles()
            .is_some_and(|s| *s.get_box().get_position() == Position::Sticky);
        if !sticky {
            return vec![0.0, 0.0];
        }
        vec![node.pin_offset().x, node.pin_offset().y]
    }

    #[wasm_bindgen(js_name = "setPageScroll")]
    pub fn set_page_scroll(&self, x: f64, y: f64) {
        let next = crate::layout::sticky::PageScroll {
            x: x as f32,
            y: y as f32,
        };
        let cur = self.page_scroll.get();
        if (cur.x - next.x).abs() < 0.01 && (cur.y - next.y).abs() < 0.01 {
            return;
        }
        self.page_scroll.set(next);
        if let Ok(mut doc) = self.doc.try_borrow_mut() {
            doc.as_mut().set_viewport_scroll(blitz_dom::Point { x, y });
        }
        if !self.layout_dirty.get() {
            self.apply_sticky_after_resolve(StickyResolve::ApplyOnly);
        } else {
            self.sticky_scroll_dirty.set(true);
        }
    }

    #[wasm_bindgen(
        js_name = "nodeScrollInfo",
        unchecked_return_type = "KsScrollInfo | null"
    )]
    pub fn node_scroll_info(&self, node_id: u32) -> Result<JsValue, JsError> {
        match self.read_scroll_info(node_id) {
            Some(i) => serde_wasm_bindgen::to_value(&i).map_err(|e| JsError::new(&e.to_string())),
            None => Ok(JsValue::NULL),
        }
    }

    pub(crate) fn read_scroll_info(&self, node_id: u32) -> Option<ScrollInfo> {
        use ::style::values::computed::{Overflow, OverscrollBehavior};
        self.ensure_layout();
        let internal_id = self.resolve_node_id(node_id);
        let doc = self.doc.try_borrow().ok()?;
        let info_result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let node = internal_id.and_then(|id| doc.get_node(id))?;
            let table_box = crate::layout::geometry::table_part_box_rect(doc.as_ref(), node);
            if !has_layout_data(node) && table_box.is_none() {
                return None;
            }
            let layout = node.final_layout();
            let (
                mut overflows_x,
                overflows_y,
                user_scrollable_x,
                user_scrollable_y,
                stop_scroll_chain_x,
                stop_scroll_chain_y,
            ) = node
                .primary_styles()
                .map(|styles| {
                    let ox = styles.clone_overflow_x();
                    let oy = styles.clone_overflow_y();
                    let overscroll_x = *styles.get_overscroll_behavior_x();
                    let overscroll_y = *styles.get_overscroll_behavior_y();
                    (
                        matches!(ox, Overflow::Scroll | Overflow::Auto | Overflow::Hidden),
                        matches!(oy, Overflow::Scroll | Overflow::Auto | Overflow::Hidden),
                        is_user_scrollable_overflow(ox),
                        is_user_scrollable_overflow(oy),
                        matches!(
                            overscroll_x,
                            OverscrollBehavior::Contain | OverscrollBehavior::None
                        ),
                        matches!(
                            overscroll_y,
                            OverscrollBehavior::Contain | OverscrollBehavior::None
                        ),
                    )
                })
                .unwrap_or((false, false, false, false, false, false));
            let has_box = generates_box(&doc, node);
            let (mut scroll_width, scroll_height) = self.node_scroll_range(&doc, node.id())?;
            let single_line_input = node
                .element_data()
                .and_then(|element| element.text_input_data())
                .is_some_and(|input| !input.is_multiline);
            let (client_width, client_height, client_top, client_left) = match table_box {
                Some(rect) => {
                    use ::style::values::specified::box_::DisplayInside;
                    let is_table = node
                        .primary_styles()
                        .is_some_and(|s| s.clone_display().inside() == DisplayInside::Table);
                    // A table root's client box is its wrapper box: the grid's border box
                    // plus the captions and outer border-spacing CSS places outside it. CSSOM
                    // View includes the table's own border there and reports clientLeft and
                    // clientTop as zero, collapsed or separated.
                    if is_table {
                        (rect.width, rect.height, 0.0, 0.0)
                    } else {
                        (
                            (rect.width - layout.border.left - layout.border.right).max(0.0),
                            (rect.height - layout.border.top - layout.border.bottom).max(0.0),
                            layout.border.top,
                            layout.border.left,
                        )
                    }
                }
                None => {
                    // A single-line text input clips its inline content at the
                    // content box, so clientWidth and clientLeft include padding.
                    if single_line_input {
                        (
                            layout.content_box_width().max(0.0),
                            (layout.size.height - layout.border.top - layout.border.bottom)
                                .max(0.0),
                            layout.border.top,
                            layout.border.left + layout.padding.left,
                        )
                    } else {
                        (
                            (layout.size.width - layout.border.left - layout.border.right).max(0.0),
                            (layout.size.height - layout.border.top - layout.border.bottom)
                                .max(0.0),
                            layout.border.top,
                            layout.border.left,
                        )
                    }
                }
            };
            // A text input scrolls its own text independently of any block scroller:
            // `scrollLeft` reads the editor's offset, and the text's overflow past the
            // content box is what `scrollLeft` clamps against.
            let mut scroll_left = node.scroll_offset().x;
            if let Some(input) = node
                .element_data()
                .and_then(|element| element.text_input_data())
                .filter(|input| !input.is_multiline)
            {
                let max_x = input
                    .max_scroll_offset(layout.content_box_width(), layout.content_box_height());
                scroll_left = f64::from(input.scroll_offset);
                scroll_width = f64::from(max_x);
                // Only real overflow may fire a `scroll` event for a `scrollLeft` write.
                overflows_x = max_x > 0.0;
            }
            Some(ScrollInfo {
                scroll_top: node.scroll_offset().y,
                scroll_left,
                scroll_width,
                scroll_height,
                client_width: client_width as f64,
                client_height: client_height as f64,
                client_top: client_top as f64,
                client_left: client_left as f64,
                content_width: (layout.size.width
                    - layout.border.left
                    - layout.border.right
                    - layout.padding.left
                    - layout.padding.right)
                    .max(0.0) as f64,
                content_height: (layout.size.height
                    - layout.border.top
                    - layout.border.bottom
                    - layout.padding.top
                    - layout.padding.bottom)
                    .max(0.0) as f64,
                has_box,
                overflows_x,
                overflows_y,
                user_scrollable_x,
                user_scrollable_y,
                stop_scroll_chain_x,
                stop_scroll_chain_y,
            })
        }));
        info_result.unwrap_or(None)
    }

    #[wasm_bindgen(
        js_name = "setNodeScrollOffset",
        unchecked_return_type = "KsScrollOffset | null"
    )]
    pub fn set_node_scroll_offset(&self, node_id: u32, x: f64, y: f64) -> Result<JsValue, JsError> {
        match self.write_scroll_offset(node_id, x, y) {
            Some(o) => serde_wasm_bindgen::to_value(&o).map_err(|e| JsError::new(&e.to_string())),
            None => Ok(JsValue::NULL),
        }
    }

    pub(crate) fn write_scroll_offset(&self, node_id: u32, x: f64, y: f64) -> Option<ScrollOffset> {
        let node_id = self.resolve_node_id(node_id)?;
        let mut doc = self.doc.try_borrow_mut().ok()?;
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let (scroll_width, scroll_height) = self.node_scroll_range(&doc, node_id)?;
            let node = doc.get_node_mut(node_id)?;
            let layout = node.final_layout();
            let clamped_y = y.clamp(0.0, scroll_height.max(0.0));
            // A text input's `scrollLeft` is the offset of its own text, clamped to the
            // text's overflow past the content box, not to the element's block scroll range.
            let text_max_x =
                node.element_data()
                    .and_then(|element| element.text_input_data())
                    .filter(|input| !input.is_multiline)
                    .map(|input| {
                        f64::from(input.max_scroll_offset(
                            layout.content_box_width(),
                            layout.content_box_height(),
                        ))
                    });
            let clamped_x = match text_max_x {
                Some(max_x) => {
                    if x.is_finite() {
                        x.clamp(0.0, max_x)
                    } else {
                        0.0
                    }
                }
                None => x.clamp(0.0, scroll_width.max(0.0)),
            };
            let previous_y = node.scroll_offset().y;
            if let Some(input) = node
                .element_data_mut()
                .and_then(|element| element.text_input_data_mut())
            {
                // Only a single-line input's horizontal offset lives in the editor;
                // a `<textarea>`'s `scrollLeft` must not overwrite its vertical scroll.
                if !input.is_multiline {
                    input.scroll_offset = clamped_x as f32;
                }
            }
            node.scroll_offset_mut().x = clamped_x;
            node.scroll_offset_mut().y = clamped_y;
            doc.note_boxes_moved(&[node_id]);
            doc.note_inner_scroll(clamped_y - previous_y);
            Some(ScrollOffset {
                x: clamped_x,
                y: clamped_y,
            })
        }));
        let offset = result.unwrap_or(None);
        drop(doc);
        if offset.is_some() {
            self.apply_sticky_after_resolve(StickyResolve::ApplyOnly);
        }
        offset
    }

    #[wasm_bindgen(js_name = "scrollNodeBy")]
    pub fn scroll_node_by(&self, node_id: u32, dx: f64, dy: f64) -> bool {
        self.ensure_layout();
        let Some(node_id) = self.resolve_node_id(node_id) else {
            return false;
        };
        let mut doc = match self.doc.try_borrow_mut() {
            Ok(d) => d,
            Err(_) => return false,
        };
        let res = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            doc.scroll_node_by_has_changed(node_id, -dx, -dy)
        }));
        drop(doc);
        let scrolled = res.unwrap_or(false);
        if scrolled {
            self.apply_sticky_after_resolve(StickyResolve::ApplyOnly);
        }
        scrolled
    }

    // Scrollable range (excess over the client box) for `node_id`, shared by scroll
    // reads and writes so both clamp to the same transformed, sticky-aware range.
    fn node_scroll_range(&self, doc: &BaseDocument, node_id: NodeId) -> Option<(f64, f64)> {
        let node = doc.get_node(node_id)?;
        if !has_layout_data(node) {
            return None;
        }
        let layout = node.final_layout();
        let scale = doc.viewport().scale_f64();
        let root = doc.root_element();
        let (mut scroll_width, mut scroll_height) = if node.id() == root.id() {
            self.cached_root_scroll_excess(doc, node, &layout, scale)
        } else {
            node_scroll_excess(doc, node, scale)
        };
        if let Some(rect) = crate::layout::geometry::table_part_box_rect(doc, node) {
            use ::style::values::specified::box_::DisplayInside;
            let is_table = node
                .primary_styles()
                .is_some_and(|s| s.clone_display().inside() == DisplayInside::Table);
            let (width, height) = if is_table {
                (rect.width, rect.height)
            } else {
                (
                    (rect.width - layout.border.left - layout.border.right).max(0.0),
                    (rect.height - layout.border.top - layout.border.bottom).max(0.0),
                )
            };
            if is_table {
                // Blitz's grid box carries outer border-spacing and caption rows CSS
                // puts outside the table wrapper; those are spacing, not overflow.
                let grid_width = layout.size.width;
                let grid_height = layout.size.height;
                scroll_width = (grid_width + scroll_width - width.max(grid_width)).max(0.0);
                scroll_height = (grid_height + scroll_height - height.max(grid_height)).max(0.0);
            } else {
                scroll_width = scroll_width.max(0.0);
                scroll_height = scroll_height.max(0.0);
            }
        }
        Some((scroll_width as f64, scroll_height as f64))
    }

    fn cached_root_scroll_excess(
        &self,
        doc: &BaseDocument,
        node: &Node,
        layout: &taffy::Layout,
        scale: f64,
    ) -> (f32, f32) {
        let epoch = self.layout_epoch.get();
        let scale_bits = scale.to_bits();
        match self.root_scroll_excess.get() {
            Some((e, s, w, h)) if e == epoch && s == scale_bits => (w, h),
            _ => {
                let (w, h) = compute_root_scroll_excess(doc, node, layout, scale);
                self.root_scroll_excess.set(Some((epoch, scale_bits, w, h)));
                (w, h)
            }
        }
    }

    /// Walk ancestors from `start_id` (stopping before `stop_id`) and return the first node
    /// with `overflow: auto | scroll` on either axis without computing subtree scroll excess.
    #[wasm_bindgen(js_name = "nextWheelScrollable")]
    pub fn next_wheel_scrollable(&self, start_id: u32, stop_id: i32, max_hops: u32) -> i32 {
        self.ensure_layout();
        let Some(mut cur) = self.resolve_node_id(start_id) else {
            return -1;
        };
        let stop = if stop_id >= 0 {
            self.resolve_node_id(stop_id as u32)
        } else {
            None
        };
        let doc = match self.doc.try_borrow() {
            Ok(d) => d,
            Err(_) => return -1,
        };
        let mut found: Option<NodeId> = None;
        for _ in 0..max_hops {
            if Some(cur) == stop {
                break;
            }
            let Some(node) = doc.get_node(cur) else {
                break;
            };
            if is_user_scroll_container(node) {
                found = Some(cur);
                break;
            }
            let Some(parent) = node.parent_id() else {
                break;
            };
            cur = parent;
        }
        drop(doc);
        match found {
            Some(id) => self.external_node_id_i32(id),
            None => -1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::query_selector_id;

    fn document(html: &str) -> DomHandle {
        let dom = DomHandle::new(html, "https://test.example/");
        dom.set_viewport(800, 600);
        dom.resolve_layout();
        dom
    }

    fn scroll_info(dom: &DomHandle, selector: &str) -> ScrollInfo {
        dom.read_scroll_info(query_selector_id(dom, selector))
            .unwrap_or_else(|| panic!("{selector} has scroll info"))
    }

    #[test]
    fn a_single_line_input_reports_its_content_box_as_the_client_box() {
        let dom = document(
            r#"<!DOCTYPE html><body style="margin:0">
            <input id="i" style="appearance:none;height:200px;width:300px;
                   border-width:10px 20px;border-style:solid;padding:2px;
                   box-sizing:content-box"></body>"#,
        );
        let info = scroll_info(&dom, "#i");
        assert_eq!((info.client_width, info.client_height), (300.0, 204.0));
        assert_eq!((info.client_left, info.client_top), (22.0, 10.0));
    }

    #[test]
    fn a_textarea_keeps_its_padding_box_as_the_client_box() {
        let dom = document(
            r#"<!DOCTYPE html><body style="margin:0">
            <textarea id="t" style="appearance:none;height:200px;width:300px;
                   border-width:10px 20px;border-style:solid;padding:2px;
                   box-sizing:content-box"></textarea></body>"#,
        );
        let info = scroll_info(&dom, "#t");
        assert_eq!((info.client_width, info.client_height), (304.0, 204.0));
        assert_eq!((info.client_left, info.client_top), (20.0, 10.0));
    }

    #[test]
    fn next_wheel_scrollable_skips_non_scrollable_and_hidden_ancestors() {
        let dom = document(
            r#"<!DOCTYPE html><body>
            <div id="outer" style="overflow-y:scroll;height:100px">
              <div id="hidden" style="overflow:hidden;height:100px">
                <div id="inner" style="overflow:auto;height:80px">
                  <div id="plain"><p id="leaf">text</p></div>
                </div>
              </div>
            </div></body>"#,
        );
        let html = query_selector_id(&dom, "html") as i32;
        let leaf = query_selector_id(&dom, "#leaf");
        let inner = query_selector_id(&dom, "#inner");
        let outer = query_selector_id(&dom, "#outer");
        assert_eq!(dom.next_wheel_scrollable(leaf, html, 64), inner as i32);
        let inner_parent = dom.parent_id(inner) as u32;
        assert_eq!(
            dom.next_wheel_scrollable(inner_parent, html, 64),
            outer as i32,
            "overflow:hidden must be skipped to reach the outer scroller"
        );
        let outer_parent = dom.parent_id(outer) as u32;
        assert_eq!(dom.next_wheel_scrollable(outer_parent, html, 64), -1);
    }

    #[test]
    fn next_wheel_scrollable_respects_stop_id_and_hop_limit() {
        let dom = document(
            r#"<!DOCTYPE html><html style="overflow:auto"><body>
            <div id="a"><div id="b"><p id="leaf">text</p></div></div></body></html>"#,
        );
        let html = query_selector_id(&dom, "html") as i32;
        let leaf = query_selector_id(&dom, "#leaf");
        assert_eq!(
            dom.next_wheel_scrollable(leaf, html, 64),
            -1,
            "must stop before stop_id even when html has overflow:auto"
        );
        assert_eq!(
            dom.next_wheel_scrollable(leaf, -1, 4),
            -1,
            "four hops stop at body before reaching html"
        );
        assert_eq!(
            dom.next_wheel_scrollable(leaf, -1, 5),
            html,
            "five hops reach html (leaf, #b, #a, body, html)"
        );
    }

    #[test]
    fn root_scroll_excess_cache_hits_on_scroll_and_invalidates_on_relayout() {
        let dom = document(
            r#"<!DOCTYPE html><html style="height:100%"><body style="margin:0;height:100%">
            <div id="spacer" style="height:2000px"></div></body></html>"#,
        );
        assert_eq!(dom.root_scroll_excess.get(), None);
        let first = scroll_info(&dom, "html");
        assert_eq!(first.scroll_height, 1400.0);
        let cached = dom.root_scroll_excess.get().expect("root excess cached");
        assert_eq!(cached.0, dom.layout_epoch());
        assert_eq!(cached.3, 1400.0);

        dom.set_page_scroll(0.0, 500.0);
        let after_scroll = scroll_info(&dom, "html");
        assert_eq!(after_scroll.scroll_height, 1400.0);
        assert_eq!(dom.root_scroll_excess.get(), Some(cached));

        let spacer = query_selector_id(&dom, "#spacer");
        dom.set_attribute(spacer, "style", "height:3200px");
        let after_grow = scroll_info(&dom, "html");
        assert_eq!(after_grow.scroll_height, 2600.0);
        let refreshed = dom.root_scroll_excess.get().expect("root excess refreshed");
        assert_ne!(refreshed.0, cached.0);
        assert_eq!(refreshed.3, 2600.0);
    }

    #[test]
    fn root_scroll_excess_ignores_sticky_pin_offset_with_transform() {
        let dom = document(
            r#"<!DOCTYPE html><html style="height:100%"><body style="margin:0;height:600px">
            <div style="height:700px"></div>
            <div id="s" style="position:sticky;bottom:0;height:50px;width:100px;transform:translateX(1px)"></div>
            </body></html>"#,
        );
        assert_eq!(scroll_info(&dom, "html").scroll_height, 150.0);
        dom.set_page_scroll(0.0, 300.0);
        assert_eq!(scroll_info(&dom, "html").scroll_height, 150.0);
    }

    #[test]
    fn scroll_range_and_write_clamp_include_transformed_sticky_overflow() {
        let dom = document(
            r#"<!DOCTYPE html><body style="margin:0">
            <div id="scroller" style="height:100px;overflow:auto">
              <div style="height:50px"></div>
              <div style="height:50px;position:sticky;bottom:20px;transform:translateY(20px)"></div>
            </div>
            <div style="height:2000px"></div></body>"#,
        );
        let scroller = query_selector_id(&dom, "#scroller");
        let info = scroll_info(&dom, "#scroller");
        assert_eq!(info.client_height, 100.0);
        assert_eq!(info.scroll_height, 20.0);
        let accepted = dom
            .write_scroll_offset(scroller, 0.0, 20.0)
            .expect("write y=20");
        assert_eq!((accepted.x, accepted.y), (0.0, 20.0));
        let clamped = dom
            .write_scroll_offset(scroller, 0.0, 50.0)
            .expect("write y=50");
        assert_eq!((clamped.x, clamped.y), (0.0, 20.0));
    }
}
