// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! A single computed-value read restyles without layout; the next geometry read lays out.

#![cfg(test)]

use crate::DomHandle;

const PLAIN_BOX: &str =
    r#"<!DOCTYPE html><body style="margin:0"><div id="t" style="width:100px;height:10px"></div>"#;

/// The node id of `selector`, which every fixture here contains.
fn element(dom: &DomHandle, selector: &str) -> u32 {
    let id = crate::test_support::query_selector_id(dom, selector);
    assert!(id > 0, "{selector} must match an element");
    id
}

fn laid_out(html: &str) -> (DomHandle, u32) {
    // Container queries are behind a stylo pref; production sets it in `start()`.
    crate::style::cssom::init_style_prefs();
    let dom = DomHandle::new(html, "https://example.com/");
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let t = element(&dom, "#t");
    (dom, t)
}

#[test]
fn computed_value_read_restyles_without_layout() {
    let (dom, t) = laid_out(PLAIN_BOX);
    let epoch = dom.layout_epoch();
    let counts = dom.resolve_counts();

    assert!(dom.set_attribute(t, "style", "width:300px;height:10px;color:rgb(1, 2, 3)"));
    assert_eq!(
        dom.computed_style_value(t, "color").as_deref(),
        Some("rgb(1, 2, 3)")
    );
    assert_eq!(
        dom.layout_epoch(),
        epoch,
        "a computed-value read must not lay out"
    );
    assert_eq!(dom.resolve_counts(), counts);
    assert!(!dom.layout_clean());
}

#[test]
fn a_mutation_after_a_style_only_flush_restyles_again() {
    let (dom, t) = laid_out(PLAIN_BOX);
    assert!(dom.set_attribute(t, "style", "width:300px;height:10px;color:rgb(1, 2, 3)"));
    assert_eq!(
        dom.computed_style_value(t, "color").as_deref(),
        Some("rgb(1, 2, 3)")
    );

    assert!(dom.set_attribute(t, "style", "width:300px;height:10px;color:rgb(4, 5, 6)"));
    assert_eq!(
        dom.computed_style_value(t, "color").as_deref(),
        Some("rgb(4, 5, 6)"),
        "a mutation after a style-only flush must restyle again"
    );
}

#[test]
fn layout_consumes_the_damage_a_style_only_flush_left() {
    let (dom, t) = laid_out(PLAIN_BOX);
    assert!(dom.set_attribute(t, "style", "width:300px;height:10px;color:rgb(1, 2, 3)"));
    dom.computed_style_value(t, "color");

    let (_, _, width, _) = dom.test_bounding_rect(t);
    assert_eq!(
        width, 300.0,
        "layout must consume the damage the style-only flush left"
    );
    assert!(dom.layout_clean());
}

#[test]
fn animating_reads_share_one_style_pass_per_clock_sample() {
    let (dom, t) = laid_out(
        r#"<!DOCTYPE html><style>@keyframes s { to { opacity: 0 } }
#t { animation: s 10s infinite }</style><div id="t"></div>"#,
    );
    assert!(dom.is_animating());
    assert!(dom.set_attribute(t, "class", "x"));
    dom.computed_style_value(t, "color");
    // Workerd freezes the animation clock for a synchronous turn; pin the sample like it does.
    dom.last_resolve_now.set(f64::INFINITY);
    let passes = dom.style_passes.get();
    for _ in 0..10 {
        dom.computed_style_value(t, "color");
    }
    assert_eq!(dom.style_passes.get(), passes);
}

#[test]
fn container_query_read_lays_out_first() {
    let (dom, t) = laid_out(
        r#"<!DOCTYPE html><style>
#c { container-type: inline-size; width: 500px }
#t { color: rgb(255, 0, 0) }
@container (min-width: 400px) { #t { color: rgb(0, 128, 0) } }
</style><body style="margin:0"><div id="c"><div id="t">x</div></div>"#,
    );
    assert_eq!(
        dom.computed_style_value(t, "color").as_deref(),
        Some("rgb(0, 128, 0)")
    );

    let c = element(&dom, "#c");
    assert!(dom.set_attribute(c, "style", "width: 300px"));
    assert_eq!(
        dom.computed_style_value(t, "color").as_deref(),
        Some("rgb(255, 0, 0)"),
        "@container rules read laid-out sizes, so the read must lay out"
    );
    assert!(dom.layout_clean());
}

#[test]
fn element_that_becomes_a_container_lays_out_on_read() {
    let (dom, t) = laid_out(
        r#"<!DOCTYPE html><style>
.q { container-type: inline-size }
#c { width: 300px }
#t { color: rgb(255, 0, 0) }
@container (max-width: 400px) { #t { color: rgb(0, 128, 0) } }
</style><body style="margin:0"><div id="c"><div id="t">x</div></div>"#,
    );
    assert_eq!(
        dom.computed_style_value(t, "color").as_deref(),
        Some("rgb(255, 0, 0)")
    );

    let c = element(&dom, "#c");
    assert!(dom.set_attribute(c, "style", "width: 350px"));
    dom.computed_style_value(t, "color");
    assert!(
        !dom.layout_clean(),
        "no container yet, so the read skipped layout"
    );

    // Turning #c into a container is a restyle; the next read must take the full path.
    // (A full resolve does not yet re-cascade against a container a restyle created.)
    assert!(dom.set_attribute(c, "class", "q"));
    dom.computed_style_value(t, "color");
    assert!(dom.layout_clean());
}

#[test]
fn flat_keyframe_animation_tick_keeps_layout_epoch_and_caches_warm() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
@keyframes flat { 0%, 95% { transform: scale(1.2); } 100% { transform: none; } }
#t { animation: flat 10s linear 0s 1; width: 40px; height: 20px; }
#p { position: fixed; top: 0; left: 0; width: 100px; height: 40px; }
</style><body style="margin:0"><div id="t"></div><div id="p"></div><div style="height:2000px"></div>"#,
    );
    assert!(dom.is_animating());
    let html = element(&dom, "html");
    let before_scroll = dom.read_scroll_info(html).unwrap();
    let before_pinned = dom.pinned_rects();
    let epoch = dom.layout_epoch();
    dom.take_damage_summary();

    // Advance clock inside the flat 0%..95% plateau: Stylo runs, produces zero damage.
    dom.last_resolve_now.set(0.0);
    dom.resolve_layout();

    assert_eq!(
        dom.layout_epoch(),
        epoch,
        "a zero-damage animation tick must not bust layout_epoch"
    );
    assert!(
        dom.root_scroll_excess.get().is_some(),
        "root_scroll_excess must stay warm across zero-damage ticks"
    );
    assert_eq!(
        dom.read_scroll_info(html).unwrap().scroll_height,
        before_scroll.scroll_height
    );
    assert_eq!(dom.pinned_rects(), before_pinned);
    assert_eq!(
        dom.take_damage_summary(),
        "{\"layout\":[],\"paint\":[],\"ink\":[],\"layoutOverflow\":false,\"paintOverflow\":false}"
    );
}

#[test]
fn repaint_only_resolve_keeps_layout_epoch_while_refreshing_pinned_rects() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
#p { position: fixed; top: 10px; left: 10px; width: 100px; height: 40px; }
#bg { height: 200px; background: linear-gradient(red, blue); }
</style><body style="margin:0"><div id="t"></div><div id="p"></div><div id="bg"></div>"#,
    );
    let p = element(&dom, "#p");
    let bg = element(&dom, "#bg");
    let before = dom.pinned_rects().unwrap();
    let epoch = dom.layout_epoch();

    // Adding an outline is REPAINT-only: layout_epoch stays stable, pinned ink rect grows.
    assert!(dom.set_attribute(p, "style", "outline: 10px solid red"));
    dom.resolve_layout();
    assert_eq!(
        dom.layout_epoch(),
        epoch,
        "paint-only resolve must not bust layout_epoch"
    );
    let after_outline = dom.pinned_rects().unwrap();
    assert!(
        after_outline[3] > before[3],
        "pinned_rects must refresh paint_outset after a paint-only outline write"
    );

    // Toggling background-attachment: fixed is REPAINT-only, but must invalidate candidates.
    assert!(dom.set_attribute(bg, "style", "background: linear-gradient(red, blue) fixed"));
    dom.resolve_layout();
    assert_eq!(
        dom.pinned_rects(),
        None,
        "background-attachment: fixed must invalidate pinned_candidates_cache"
    );
}

#[test]
fn viewport_resize_without_media_or_vw_still_relayouts_and_bumps_epoch() {
    let (dom, t) = laid_out(
        r#"<!DOCTYPE html><body style="margin:0"><div id="t" style="height:20px">x</div></body>"#,
    );
    let (_, _, w_before, _) = dom.test_bounding_rect(t);
    assert_eq!(w_before, 800.0);
    let epoch = dom.layout_epoch();

    dom.set_viewport(400, 600);
    dom.resolve_layout();

    let (_, _, w_after, _) = dom.test_bounding_rect(t);
    assert_eq!(
        w_after, 400.0,
        "viewport resize must relayout even with zero style damage"
    );
    assert!(
        dom.layout_epoch() > epoch,
        "viewport resize must advance layout_epoch"
    );
}

#[test]
fn anonymous_table_cells_do_not_leak_permanent_layout_damage_into_summary() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
@keyframes flat { 0%, 95% { transform: scale(1.1); } 100% { transform: none; } }
#t { animation: flat 10s linear 0s 1; }
</style><body><div id="t"></div><table><tr>plain text cell</tr></table></body>"#,
    );
    let _ = dom.take_damage_summary();

    dom.last_resolve_now.set(0.0);
    dom.resolve_layout();
    assert_eq!(
        dom.take_damage_summary(),
        "{\"layout\":[],\"paint\":[],\"ink\":[],\"layoutOverflow\":false,\"paintOverflow\":false}",
        "anonymous table cells must not keep reporting layout damage on every animation tick"
    );
}

#[test]
fn transform_only_resolve_keeps_pinned_candidates_epoch_while_updating_rects() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
#p { position: fixed; top: 10px; left: 10px; width: 100px; height: 40px; transform: translateX(0px); }
</style><body style="margin:0"><div id="t"></div><div id="p"></div>"#,
    );
    let p = element(&dom, "#p");
    let before = dom.pinned_rects().unwrap();
    let cand_epoch = dom.pinned_candidates_epoch.get();

    assert!(dom.set_attribute(p, "style", "transform: translateX(50px)"));
    dom.resolve_layout();
    assert_eq!(
        dom.pinned_candidates_epoch.get(),
        cand_epoch,
        "transform-only change cannot add or remove pinned candidates"
    );
    let after = dom.pinned_rects().unwrap();
    assert_eq!(after[1], before[1] + 50.0);
}

#[test]
fn inline_svg_color_change_still_rebuilds_via_propagated_construct_damage() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><body style="margin:0">
<div id="t" style="color: rgb(255, 0, 0)">
  <svg id="s" width="20" height="20"><rect width="20" height="20" fill="currentColor"/></svg>
</div></body>"#,
    );
    let t = element(&dom, "#t");
    let epoch = dom.layout_epoch();

    assert!(dom.set_attribute(t, "style", "color: rgb(0, 128, 0)"));
    dom.resolve_layout();
    assert!(
        dom.layout_epoch() > epoch,
        "propagated <svg> CONSTRUCT_BOX escalation must run construction and advance epoch"
    );
}

#[test]
fn viewport_resize_with_a_size_container_still_bumps_the_epoch() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>#c { container-type: inline-size }</style>
        <body style="margin:0"><div id="c"><div id="t" style="height:20px">x</div></div></body>"#,
    );
    let epoch = dom.layout_epoch();
    dom.set_viewport(400, 600);
    dom.resolve_layout();
    assert!(
        dom.layout_epoch() > epoch,
        "container settle relayout must not clear layout_changed from the main pass"
    );
}

#[test]
fn page_scroll_after_zero_damage_or_repaint_mutation_still_pins_sticky() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>body { margin: 0 }
#s { position: sticky; top: 0; height: 20px; width: 100%; background: red }
#t { height: 2000px; background: blue }</style>
<div id="s">h</div><div id="t"></div>"#,
    );
    let s = element(&dom, "#s");
    let t = element(&dom, "#t");
    assert_eq!(dom.sticky_shift(s)[1], 0.0);

    // Zero-damage attribute write leaves layout dirty so set_page_scroll defers pinning.
    assert!(dom.set_attribute(t, "data-noop", "1"));
    dom.set_page_scroll(0.0, 600.0);
    dom.resolve_layout();
    assert_eq!(
        dom.sticky_shift(s)[1],
        600.0,
        "deferred page scroll must still pin sticky elements on a zero-damage resolve"
    );

    // Paint-only mutation followed by scroll back to 0 must also unpin sticky.
    assert!(dom.set_attribute(t, "style", "background: green"));
    dom.set_page_scroll(0.0, 0.0);
    dom.resolve_layout();
    assert_eq!(
        dom.sticky_shift(s)[1],
        0.0,
        "deferred page scroll to 0 must unpin sticky elements on a paint-only resolve"
    );
}

#[test]
fn zero_damage_restyles_do_not_grow_size_container_nodes() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
@keyframes same { from { transform: none } to { transform: none } }
#c { container-type: inline-size; animation: same 10s linear 0s infinite; width: 40px; height: 20px; }
</style><body style="margin:0"><div id="c"><div id="t">x</div></div></body>"#,
    );
    let c = element(&dom, "#c");
    let before = {
        let doc = dom.doc.borrow();
        let count = doc.as_ref().size_container_node_count();
        drop(doc);
        count
    };
    assert_eq!(before, 1);

    for i in 0..4 {
        assert!(dom.set_attribute(c, "data-noop", &i.to_string()));
        dom.last_resolve_now.set(0.0);
        dom.resolve_layout();
    }
    let after = {
        let doc = dom.doc.borrow();
        let count = doc.as_ref().size_container_node_count();
        drop(doc);
        count
    };
    assert_eq!(
        after, before,
        "zero-damage animation and attribute restyles must not grow size_container_nodes"
    );
}

#[test]
fn animation_on_element_with_pseudo_and_pending_font_does_not_rescan_fonts() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
@font-face { font-family: "UnusedIcon"; src: url("https://example.com/unused.woff2"); }
@keyframes pulse { from { opacity: 0.3 } to { opacity: 0.9 } }
#t { animation: pulse 2s linear infinite; }
#t::before { content: "x"; }
</style><body><div id="t">hello</div></body>"#,
    );
    let before = {
        let doc = dom.doc.borrow();
        let count = doc.as_ref().font_scan_count();
        drop(doc);
        count
    };
    for _ in 0..3 {
        dom.last_resolve_now.set(0.0);
        dom.resolve_layout();
    }
    let after = {
        let doc = dom.doc.borrow();
        let count = doc.as_ref().font_scan_count();
        drop(doc);
        count
    };
    assert_eq!(
        after, before,
        "opacity animation on an element with ::before must not trigger font rescans"
    );
}

#[test]
fn incremental_rounding_updates_moved_siblings_inline_wrap_and_keeps_sticky_pin() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
body { margin: 0; font-size: 16px; }
#s { position: sticky; top: 0; height: 20px; width: 100px; }
#grow { height: 20px; }
#after { height: 30px; }
#wrap { width: 400px; }
</style>
<div id="s">h</div>
<div id="grow"></div>
<div id="after"></div>
<div id="wrap"><p id="t">one two three four five six seven eight nine ten eleven twelve</p></div>
<div style="height: 2000px"></div>"#,
    );
    let s = element(&dom, "#s");
    let grow = element(&dom, "#grow");
    let after = element(&dom, "#after");
    let wrap = element(&dom, "#wrap");
    let t = element(&dom, "#t");

    dom.set_page_scroll(0.0, 300.0);
    assert_eq!(dom.sticky_shift(s)[1], 300.0);
    let (_, after_y0, _, _) = dom.test_bounding_rect(after);
    let (_, _, _, wrap_h0) = dom.test_bounding_rect(t);

    // Grow an in-flow block and narrow an inline container: moved sibling shifts down,
    // inline paragraph re-breaks taller, and the untouched pinned sticky stays pinned.
    assert!(dom.set_attribute(grow, "style", "height: 70px"));
    assert!(dom.set_attribute(wrap, "style", "width: 80px"));
    dom.resolve_layout();

    let (_, after_y1, _, _) = dom.test_bounding_rect(after);
    let (_, _, _, wrap_h1) = dom.test_bounding_rect(t);
    assert_eq!(after_y1, after_y0 + 50.0);
    assert!(
        wrap_h1 > wrap_h0,
        "narrowed inline root must re-break under incremental rounding"
    );
    assert_eq!(dom.sticky_shift(s)[1], 300.0);
}

#[test]
fn incremental_rounding_updates_vertical_writing_mode_and_abspos_children() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
body { margin: 0; }
#v { writing-mode: vertical-rl; width: 200px; height: 100px; }
#vc { width: 40px; height: 40px; }
#cb { position: relative; margin-top: 20px; width: 200px; height: 100px; }
#abs { position: absolute; top: 10px; left: 10px; width: 30px; height: 30px; }
</style>
<div id="v"><div id="vc"></div></div>
<div id="cb"><div id="abs"></div></div><div id="t"></div>"#,
    );
    let v = element(&dom, "#v");
    let vc = element(&dom, "#vc");
    let cb = element(&dom, "#cb");
    let abs = element(&dom, "#abs");

    let (vc_x0, _, _, _) = dom.test_bounding_rect(vc);
    let (_, abs_y0, _, _) = dom.test_bounding_rect(abs);

    // Resizing a vertical-rl container flips its children's physical x even when their
    // logical location is still (0, 0); moving #cb shifts its hoisted abspos descendant.
    assert!(dom.set_attribute(v, "style", "width: 320px"));
    assert!(dom.set_attribute(cb, "style", "margin-top: 60px"));
    dom.resolve_layout();

    let (vc_x1, _, _, _) = dom.test_bounding_rect(vc);
    let (_, abs_y1, _, _) = dom.test_bounding_rect(abs);
    assert_eq!(vc_x1, vc_x0 + 120.0);
    assert_eq!(abs_y1, abs_y0 + 40.0);
}

#[test]
fn incremental_rounding_updates_horizontal_subtree_resized_in_vertical_placer() {
    let (dom, t) = laid_out(
        r#"<!DOCTYPE html><style>
body { margin: 0; }
#v { writing-mode: vertical-rl; width: 100.6px; height: 200.6px; }
#h { writing-mode: horizontal-tb; width: 60.4px; height: 30.6px; }
#t { width: 20.4px; height: 10.6px; }
</style><div id="v"><div id="h"><div id="t"></div></div></div>"#,
    );
    let h = element(&dom, "#h");
    assert_eq!(dom.test_bounding_rect(t), (40.0, 0.0, 21.0, 11.0));

    // Resizing a horizontal box inside a vertical-rl placer shifts its physical x from
    // 40.2 to 40.0, changing its child's rounded width from 21 to 20.
    assert!(dom.set_attribute(h, "style", "width: 60.6px"));
    dom.resolve_layout();
    assert_eq!(dom.test_bounding_rect(t), (40.0, 0.0, 20.0, 11.0));
}

#[test]
fn incremental_rounding_updates_inline_reparented_out_of_anonymous_block() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
body { margin: 0; }
#b { height: 25.4px; }
#t { display: inline-block; width: 102px; height: 44.4px; }
</style><div id="b"></div><span id="t"></span>"#,
    );
    let b = element(&dom, "#b");
    let t = element(&dom, "#t");
    assert_eq!(dom.test_bounding_rect(t), (0.0, 25.0, 102.0, 45.0));

    // Hiding the block sibling removes the anonymous wrapper and reparents #t to body at y=0
    // without changing #t's own unrounded_layout; rounded height must drop from 45 to 44.
    assert!(dom.set_attribute(b, "style", "display: none"));
    dom.resolve_layout();
    assert_eq!(dom.test_bounding_rect(t), (0.0, 0.0, 102.0, 44.0));
}

#[test]
fn incremental_rounding_preserves_subpixel_offset_on_rebuilt_list_items() {
    let (dom, _t) = laid_out(
        r#"<!DOCTYPE html><style>
body { margin: 0; }
ul { margin: 0; padding-left: 20px; }
li { height: 20px; padding-left: 0.4px; }
</style><ul id="u"><li id="t">a</li></ul>"#,
    );
    let u = element(&dom, "#u");
    let t = element(&dom, "#t");
    let subpixel = || {
        let doc = dom.doc.borrow();
        let node = doc
            .as_ref()
            .get_node(dom.resolve_node_id(t).unwrap())
            .unwrap();
        let off = node
            .element_data()
            .unwrap()
            .list_item_data()
            .unwrap()
            .content_box_subpixel_offset;
        drop(doc);
        off
    };
    let before = subpixel();
    assert!(
        before.x.abs() > 0.1,
        "test setup must produce a non-zero subpixel offset, got {before:?}"
    );

    let extra = dom.create_element("li");
    dom.append_child_node(u, extra);
    dom.resolve_layout();
    assert_eq!(
        subpixel(),
        before,
        "rebuilt list item must keep its rounded content_box_subpixel_offset"
    );
}
