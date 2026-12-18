// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

use super::inline_eviction::{is_evicted, setup_with};
use crate::DomHandle;
use crate::test_support::query_selector_id;
use blitz_dom::node::{ImageData, SpecialElementData};

fn rect_of(dom: &DomHandle, selector: &str) -> (f32, f32, f32, f32) {
    let id = query_selector_id(dom, selector);
    dom.test_bounding_rect(id)
}

#[test]
fn empty_table_positions_abspos_children_and_clears_removed_hoisted_rows() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><body style="margin:0">
        <div style="display:table;position:relative;padding:1px 2px;width:100px">
          <div id="abs" style="position:absolute;width:50%;height:10px">x</div>
        </div>
        <table id="t" style="position:relative">
          <tr id="r"><td style="position:absolute">HELLO</td></tr>
        </table></body>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();

    let (x, y, w, h) = rect_of(&dom, "#abs");
    assert_eq!((x, y, w, h), (2.0, 1.0, 52.0, 10.0));

    let row_id = query_selector_id(&dom, "#r");
    dom.remove_node(row_id);
    dom.resolve_layout();

    let table_id = crate::blitz_node_id(query_selector_id(&dom, "#t"));
    let doc = dom.doc.borrow();
    let hoisted_empty = doc
        .get_node(table_id)
        .and_then(|n| n.hoisted_children())
        .is_none_or(|list| list.is_empty());
    assert!(
        hoisted_empty,
        "removed abspos row remained hoisted on table"
    );
}

#[test]
fn streamed_ascii_preserves_synthetic_font_run_boundaries() {
    let mut body = String::new();
    for _ in 0..70 {
        body.push_str("<p style='margin:0;height:30px'>x</p>");
    }
    body.push_str(
        "<p id='target' style='margin:0;display:inline-block;width:max-content;\
         font-family:serif;font-size:100px'><i>A</i>V</p>",
    );
    let html = format!("<!DOCTYPE html><body style='margin:0'>{body}</body>");

    let keep = setup_with(&html, None);
    let evict = setup_with(&html, Some(2.0));
    assert!(
        is_evicted(&evict, "target"),
        "target should take the streamed/evicted path"
    );
    assert_eq!(rect_of(&evict, "#target"), rect_of(&keep, "#target"));
}

#[test]
fn deferred_svg_rejects_viewport_units_and_keeps_layout_parity_on_lazy_parse() {
    let dom = DomHandle::new(
        r##"<!DOCTYPE html><body style="margin:0">
        <style>svg { width: auto; height: auto; }</style>
        <svg id="vw" viewBox="0 0 10 10" width="50vw" height="50vw">
          <rect width="10" height="10" fill="#f00"/>
        </svg>
        <svg id="px" viewBox="0 0 40 20" width="40" height="20">
          <rect width="40" height="20" fill="#0f0"/>
        </svg></body>"##,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();

    let (_, _, vw_w, vw_h) = rect_of(&dom, "#vw");
    assert_eq!((vw_w, vw_h), (400.0, 400.0));

    let px_id = crate::blitz_node_id(query_selector_id(&dom, "#px"));
    let before = rect_of(&dom, "#px");
    {
        let doc = dom.doc.borrow();
        let node = doc.get_node(px_id).unwrap();
        let is_deferred = matches!(
            node.element_data().unwrap().special_data(),
            SpecialElementData::Image(img) if matches!(img.as_ref(), ImageData::DeferredSvg(_))
        );
        assert!(is_deferred, "pixel-sized inline SVG should defer parsing");
        assert!(doc.resolve_svg_image_data(px_id).is_some());
    }
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#px"), before);
}

#[test]
fn collapsed_border_table_inline_root_cells_preserve_width() {
    let dom = DomHandle::new(
        r##"<!DOCTYPE html><body style="margin:8px">
        <table id="t" style="border-collapse:collapse">
          <tr style="border:1px solid #000"><td>1</td><th style="width:50px">1</th></tr>
        </table></body>"##,
        "https://test.example/",
    );
    dom.set_viewport(640, 480);
    dom.resolve_layout();

    let (_, _, w, _) = rect_of(&dom, "#t");
    assert_eq!(w, 64.0);
}

#[test]
fn streamed_ascii_rejects_full_width_pre_display_contents_abs_and_relpos_span_oof() {
    let mut body = String::new();
    for i in 0..70 {
        body.push_str(&format!(
            "<p id='f{i}' style='margin:0;font:16px/20px serif'>filler {i}</p>"
        ));
    }
    let missing = "MISSING ".repeat(40);
    body.push_str(&format!(
        "<div id='fw' style='display:inline-block;width:max-content;white-space:pre;\
         text-transform:full-width'>Hello World 123</div>\
         <p id='dc' style='margin:0;width:300px;font:16px/20px serif'>x\
         <span style='display:contents;position:absolute;left:0;top:0'>{missing} \
         <span style='position:absolute;left:0;top:0;width:10px;height:10px'></span>\
         </span> tail</p>\
         <p id='rp' style='margin:0;font:16px/20px serif'>hello \
         <span style='position:relative'>world\
         <span id='rpa' style='position:absolute;left:0;top:0;width:10px;height:10px'></span>\
         </span></p>"
    ));
    let html = format!("<!DOCTYPE html><body style='margin:0'>{body}</body>");

    let keep = setup_with(&html, None);
    let evict = setup_with(&html, Some(2.0));
    assert!(
        is_evicted(&evict, "f69"),
        "tail filler root should be streamed/evicted"
    );
    assert_eq!(rect_of(&evict, "#fw"), rect_of(&keep, "#fw"));
    assert_eq!(rect_of(&evict, "#dc"), rect_of(&keep, "#dc"));
    assert_eq!(rect_of(&evict, "#rpa"), rect_of(&keep, "#rpa"));
}

#[test]
fn sticky_candidate_cache_tracks_toggles_through_node_tree() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><body style="margin:0;height:2000px">
        <div id="a" style="position:sticky;top:10px;height:20px">A</div>
        <div id="b" style="position:static;top:10px;height:20px">B</div></body>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();

    let a_id = query_selector_id(&dom, "#a");
    let b_id = query_selector_id(&dom, "#b");
    dom.set_attribute(a_id, "style", "position:static;top:10px;height:20px");
    dom.set_attribute(b_id, "style", "position:sticky;top:10px;height:20px");
    dom.resolve_layout();
    dom.set_page_scroll(0.0, 200.0);
    dom.resolve_layout();

    let (_, ay, _, _) = rect_of(&dom, "#a");
    let (_, by, _, _) = rect_of(&dom, "#b");
    assert_eq!(ay, 0.0);
    assert_eq!(by, 210.0);
}

#[test]
fn multi_doc_font_marker_clearing_is_doc_scoped() {
    use blitz_dom::DocumentConfig;
    use blitz_dom::net::face_pending_for_style;
    use blitz_html::{HtmlDocument, HtmlProvider};
    use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
    use std::sync::{Arc, Mutex};

    const MONO: &[u8] = include_bytes!("../../../../engine/public/fonts/NotoSansMono.ttf");
    type HeldRequests = Mutex<Vec<(usize, String, Box<dyn NetHandler>)>>;
    struct Hold {
        css: String,
        held: HeldRequests,
    }
    impl NetProvider for Hold {
        fn fetch(&self, doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
            let url = request.url.to_string();
            if request.url.path() == "/s.css" {
                handler.bytes(url, Bytes::from(self.css.clone()));
            } else {
                self.held.lock().unwrap().push((doc_id, url, handler));
            }
        }
    }

    let css = r#"@font-face { font-family: "repro-f8-fam"; src: url("/f"); }
        p { font-family: "repro-f8-fam", serif; }"#;
    let html = r#"<!DOCTYPE html><link rel="stylesheet" href="/s.css"><p>hi</p>"#;
    let net = Arc::new(Hold {
        css: css.to_string(),
        held: Mutex::default(),
    });
    let make_doc = || {
        let mut doc = HtmlDocument::from_html(
            html,
            DocumentConfig {
                base_url: Some("https://test.example/".to_string()),
                net_provider: Some(net.clone()),
                html_parser_provider: Some(Arc::new(HtmlProvider)),
                ..Default::default()
            },
        );
        doc.resolve(0.0);
        doc
    };

    let mut doc1 = make_doc();
    let mut doc2 = make_doc();
    let held = std::mem::take(&mut *net.held.lock().unwrap());
    assert_eq!(held.len(), 2);
    let mut it = held.into_iter();
    let (_, url1, h1) = it.next().unwrap();
    let (_, url2, h2) = it.next().unwrap();

    // Doc 2 receives unsniffable bytes (`FontFaceSourceFormatKeyword::None`),
    // then doc 1 gets a valid font.
    h2.bytes(url2, Bytes::from_static(b"<html>404</html>"));
    h1.bytes(url1, Bytes::from_static(MONO));
    doc1.resolve(0.0);
    doc2.resolve(0.0);

    assert!(
        !face_pending_for_style("repro-f8-fam", parley::fontique::FontStyle::Normal),
        "doc 2 parse failure must not clear doc 1's marker and leak doc 2's marker"
    );
    drop((doc1, doc2));
}

#[test]
fn display_contents_preserved_whitespace_with_block_does_not_recurse() {
    for html in [
        r#"<!DOCTYPE html><body><pre style="display:contents">  <section></section></pre></body>"#,
        r#"<!DOCTYPE html><body><div style="display:flex"><pre style="display:contents">  <div></div></pre></div></body>"#,
    ] {
        let dom = DomHandle::new(html, "https://test.example/");
        dom.set_viewport(320, 240);
        dom.resolve_layout();
        let (_, _, w, _) = rect_of(&dom, "body");
        assert_eq!(w, 304.0);
    }
}

#[test]
fn streamed_ascii_preserves_variation_run_boundaries() {
    let mut body = String::new();
    for _ in 0..70 {
        body.push_str("<p style='margin:0;height:30px'>x</p>");
    }
    body.push_str(
        "<p id='target' style='margin:0;display:inline-block;width:max-content;\
         font-family:serif;font-size:100px'><span style='font-optical-sizing:none'>A</span>V</p>",
    );
    let html = format!("<!DOCTYPE html><body style='margin:0'>{body}</body>");

    let keep = setup_with(&html, None);
    let evict = setup_with(&html, Some(2.0));
    assert!(
        is_evicted(&evict, "target"),
        "target should take the streamed/evicted path"
    );
    assert_eq!(rect_of(&evict, "#target"), rect_of(&keep, "#target"));
}

#[test]
fn streamed_ascii_uses_emoji_fallback_for_emoji_presentation_extra_chars() {
    const EMOJI: &[u8] =
        include_bytes!("../../../../engine/public/fonts/noto-color-emoji.shaping.otf");
    let _ = crate::resources::fonts::get_or_init_font_context();
    assert!(crate::resources::fonts::register_emoji_font(EMOJI));

    let mut body = String::new();
    for _ in 0..70 {
        body.push_str("<p style='margin:0;height:30px'>x</p>");
    }
    body.push_str(
        "<div id='target' style='display:inline-block;width:max-content;margin:0;\
         font-family:monospace;font-size:16px;line-height:20px'>a\u{231B}b \u{2705} \u{274C} \u{1F530}</div>",
    );
    let html = format!("<!DOCTYPE html><body style='margin:0'>{body}</body>");

    let keep = setup_with(&html, None);
    let evict = setup_with(&html, Some(2.0));
    assert!(
        is_evicted(&evict, "target"),
        "target should take the streamed/evicted path"
    );
    assert_eq!(rect_of(&evict, "#target"), rect_of(&keep, "#target"));
}

#[test]
fn table_row_and_row_group_display_none_releases_cell_layout_state() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><table>
          <tbody id="tb">
            <tr id="r1"><td id="c1">cell 1</td></tr>
            <tr id="r2"><td id="c2">cell 2</td></tr>
            <tr id="dc_tr" style="display:contents"><td id="c3">cell 3</td></tr>
          </tbody>
          <tbody id="dc_tb" style="display:contents">
            <tr><td id="c4">cell 4</td></tr>
          </tbody>
        </table>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();

    for cell_sel in ["#c1", "#c2", "#c3", "#c4"] {
        let cell_id = crate::blitz_node_id(query_selector_id(&dom, cell_sel));
        let doc = dom.doc.borrow();
        let cell = doc.get_node(cell_id).unwrap().element_data().unwrap();
        assert!(
            cell.layout_data.get().is_some(),
            "{cell_sel} should have layout before hiding"
        );
    }

    for (hide_sel, cell_sel) in [
        ("#r1", "#c1"),
        ("#dc_tr", "#c3"),
        ("#tb", "#c2"),
        ("#dc_tb", "#c4"),
    ] {
        let target = query_selector_id(&dom, hide_sel);
        let cell_id = crate::blitz_node_id(query_selector_id(&dom, cell_sel));
        dom.set_attribute(target, "style", "display:none");
        dom.resolve_layout();
        let doc = dom.doc.borrow();
        let cell = doc.get_node(cell_id).unwrap().element_data().unwrap();
        assert!(
            cell.layout_data.get().is_none(),
            "hiding {hide_sel} kept {cell_sel} layout_data"
        );
        assert!(
            cell.inline_layout_data().is_none(),
            "hiding {hide_sel} kept {cell_sel} inline layout"
        );
    }
}

#[test]
fn root_vertical_writing_mode_with_horizontal_body_keeps_root_layout_wm() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="writing-mode:vertical-rl;padding-inline-start:20px">
          <body id="b" style="margin:0;writing-mode:horizontal-tb">
            <div id="a" style="width:100px;height:50px"></div>
          </body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 400.0, 70.0));
    assert_eq!(rect_of(&dom, "#b"), (0.0, 20.0, 400.0, 50.0));
    assert_eq!(rect_of(&dom, "#a"), (0.0, 20.0, 100.0, 50.0));

    let sized = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="writing-mode:vertical-rl;width:200px;height:150px">
          <body style="margin:0;writing-mode:horizontal-tb"></body>
        </html>"#,
        "https://test.example/",
    );
    sized.set_viewport(400, 300);
    sized.resolve_layout();
    let (_, _, w, h) = rect_of(&sized, "#h");
    assert_eq!((w, h), (200.0, 150.0));
}

#[test]
fn root_vertical_writing_mode_with_horizontal_body_uses_body_direction() {
    let ltr = DomHandle::new(
        r#"<!DOCTYPE html>
        <html style="writing-mode:vertical-rl;display:flex;width:400px;height:100px">
          <body id="b" style="margin:0;writing-mode:horizontal-tb;width:100px;height:50px"></body>
        </html>"#,
        "https://test.example/",
    );
    ltr.set_viewport(400, 300);
    ltr.resolve_layout();
    assert_eq!(rect_of(&ltr, "#b"), (0.0, 0.0, 100.0, 50.0));

    let rtl = DomHandle::new(
        r#"<!DOCTYPE html>
        <html style="writing-mode:vertical-rl;display:flex;width:400px;height:100px">
          <body id="b" style="margin:0;writing-mode:horizontal-tb;direction:rtl;width:100px;height:50px"></body>
        </html>"#,
        "https://test.example/",
    );
    rtl.set_viewport(400, 300);
    rtl.resolve_layout();
    assert_eq!(rect_of(&rtl, "#b"), (300.0, 0.0, 100.0, 50.0));
}

#[test]
fn root_vertical_writing_mode_with_horizontal_inline_body_sizes_from_root_wm() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="writing-mode:vertical-rl;width:200px;font-size:16px;line-height:20px">
          <body style="margin:0;display:inline;writing-mode:horizontal-tb">hello</body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 200.0, 20.0));
}

#[test]
fn body_without_box_does_not_propagate_writing_mode_to_root() {
    let contents = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="writing-mode:vertical-rl;width:200px;height:100px">
          <body id="b" style="display:contents;margin:0;writing-mode:horizontal-tb">
            <div id="a" style="width:40px;height:20px"></div>
          </body>
        </html>"#,
        "https://test.example/",
    );
    contents.set_viewport(400, 300);
    contents.resolve_layout();
    assert_eq!(rect_of(&contents, "#h"), (200.0, 0.0, 200.0, 100.0));
    assert_eq!(rect_of(&contents, "#a"), (360.0, 0.0, 40.0, 20.0));

    let none = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="writing-mode:vertical-rl;width:200px;height:100px">
          <body style="display:none;margin:0;writing-mode:horizontal-tb"></body>
        </html>"#,
        "https://test.example/",
    );
    none.set_viewport(400, 300);
    none.resolve_layout();
    assert_eq!(rect_of(&none, "#h"), (200.0, 0.0, 200.0, 100.0));
}

#[test]
fn root_inline_body_rtl_sets_root_base_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="width:200px">
          <body id="b" style="margin:0;display:inline-block;direction:rtl;width:100px;height:20px"></body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#b"), (300.0, 0.0, 100.0, 20.0));
}

#[test]
fn root_inline_uses_body_propagated_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html style="direction:rtl;width:200px;font-size:16px;line-height:20px">
          <body style="margin:0;display:inline;direction:ltr"><span id="s" style="display:inline-block;width:50px;height:10px"></span></body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let (x, _, w, h) = rect_of(&dom, "#s");
    assert_eq!((x, w, h), (0.0, 50.0, 10.0));
}

#[test]
fn abspos_root_self_start_uses_root_layout_wm_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="position:absolute;left:0;right:0;top:0;width:50px;height:10px;margin:0;direction:ltr;justify-self:self-start">
          <body style="margin:0;direction:rtl;height:10px"></body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (350.0, 0.0, 50.0, 10.0));
}

#[test]
fn root_table_uses_body_propagated_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html style="display:table;width:100px;border-spacing:0;direction:ltr">
          <body style="display:table-row;direction:rtl;margin:0">
            <div id="a" style="display:table-cell;width:50px;height:10px"></div>
            <div id="b" style="display:table-cell;width:50px;height:10px"></div>
          </body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#a"), (350.0, 0.0, 50.0, 10.0));
    assert_eq!(rect_of(&dom, "#b"), (300.0, 0.0, 50.0, 10.0));
}

#[test]
fn deferred_inline_svg_font_shorthand_disables_em_deferral() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html><head><style>#s{width:auto;height:auto}</style></head>
        <body style="margin:0"><svg id="s" style="font:20px Arial" width="2em" height="2em">
          <rect width="10" height="10" fill="red"/></svg></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#s"), (0.0, 0.0, 40.0, 40.0));
}

#[test]
fn deferred_svg_ignores_namespaced_sizing_attributes() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html><head><style>#s { width:auto; height:40px }</style></head>
        <body style="margin:0"><svg id="s" height="40" viewBox="0 0 2 1"></svg></body></html>"#,
        "https://test.example/",
    );
    let s = query_selector_id(&dom, "#s");
    assert!(dom.set_attribute_ns(
        s,
        "http://www.w3.org/XML/1998/namespace",
        "xml:width",
        "200px"
    ));
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let (_, _, width, _) = rect_of(&dom, "#s");
    assert_eq!(width, 80.0);

    let s_id = crate::blitz_node_id(s);
    assert!(dom.doc.borrow().resolve_svg_image_data(s_id).is_some());
    dom.resolve_layout();
    let (_, _, width, _) = rect_of(&dom, "#s");
    assert_eq!(width, 80.0);
}

#[test]
fn streamed_line_clamp_keeps_fractional_line_height() {
    let mut body = String::new();
    for _ in 0..64 {
        body.push_str("<p style='margin:0;height:1px;font-size:1px;line-height:1px'>x</p>");
    }
    body.push_str(
        "<p id='target' style='margin:0;width:278px;font-size:15px;line-height:1.63;\
         font-family:serif;-webkit-line-clamp:1;display:-webkit-box;\
         -webkit-box-orient:vertical'>ipsum — amet — magna ut consectetur — </p>",
    );
    let html = format!("<!DOCTYPE html><body style='margin:0'>{body}</body>");
    let keep = setup_with(&html, None);
    let evict = setup_with(&html, Some(2.0));
    assert!(
        is_evicted(&evict, "target"),
        "target should take the streamed/evicted path"
    );
    assert_eq!(rect_of(&evict, "#target"), rect_of(&keep, "#target"));
    let keep_id = query_selector_id(&keep, "#target");
    let evict_id = query_selector_id(&evict, "#target");
    assert_eq!(
        evict.computed_style_value(evict_id, "height"),
        keep.computed_style_value(keep_id, "height")
    );
}

#[test]
fn streamed_line_clamp_matches_live_when_truncation_drops_two_lines() {
    let mut body = String::new();
    for _ in 0..64 {
        body.push_str("<p style='margin:0;height:1px;font-size:1px;line-height:1px'>x</p>");
    }
    let text = "ipsum — amet — magna ut consectetur — ".repeat(3);
    body.push_str(&format!(
        "<p id='target' style='margin:0;width:278px;font-size:15px;line-height:1.63;\
         font-family:serif;-webkit-line-clamp:2;display:-webkit-box;\
         -webkit-box-orient:vertical'>{text}</p>"
    ));
    let html = format!("<!DOCTYPE html><body style='margin:0'>{body}</body>");
    let keep = setup_with(&html, None);
    let evict = setup_with(&html, Some(2.0));
    assert!(
        is_evicted(&evict, "target"),
        "target should take the streamed/evicted path"
    );
    let keep_id = query_selector_id(&keep, "#target");
    let evict_id = query_selector_id(&evict, "#target");
    assert_eq!(
        evict.computed_style_value(evict_id, "height"),
        keep.computed_style_value(keep_id, "height")
    );
    assert_eq!(rect_of(&evict, "#target"), rect_of(&keep, "#target"));
}

#[test]
fn root_inline_float_relative_inset_uses_body_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html style="width:400px;height:100px;direction:ltr"><body style="margin:0;display:inline;direction:rtl"><span id="f" style="float:left;position:relative;left:10px;right:20px;width:50px;height:20px"></span><span id="x" style="display:inline-block;width:20px;height:10px"></span></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#f").0, -20.0);
}

#[test]
fn removing_collapsed_cell_border_matches_fresh_layout() {
    let original = r#"<!doctype html><html style="writing-mode:vertical-rl"><head><style>body{margin:0} td,th{vertical-align:baseline}</style></head><body><table id="t0" style="border-collapse:collapse"><tr id="r0_2"><td id="c0_2_0">hello world</td><td id="c0_2_1" style="padding:2px 4px;border:1px solid red"></td><td id="c0_2_2">x y z</td></tr></table></body></html>"#;
    let fresh = original.replace("padding:2px 4px;border:1px solid red", "padding:2px 4px");
    let inc = DomHandle::new(original, "https://test.example/");
    inc.set_viewport(400, 300);
    inc.resolve_layout();
    let cell = query_selector_id(&inc, "#c0_2_1");
    inc.set_attribute(cell, "style", "padding:2px 4px");
    inc.resolve_layout();
    let fresh_dom = DomHandle::new(&fresh, "https://test.example/");
    fresh_dom.set_viewport(400, 300);
    fresh_dom.resolve_layout();
    assert_eq!(rect_of(&inc, "#t0"), rect_of(&fresh_dom, "#t0"));
    assert_eq!(rect_of(&inc, "#c0_2_2"), rect_of(&fresh_dom, "#c0_2_2"));
}

#[test]
fn incremental_cell_mutation_keeps_bottom_valign() {
    let original = r#"<!doctype html><html style="writing-mode:vertical-rl"><head><style>td,th{vertical-align:baseline}</style></head><body><table id="t0"><tr id="r0_0"><td id="c0_0_0" colspan="3"></td><td id="c0_0_1"></td><th id="c0_0_2">x y z</th></tr><tr id="r0_1"><td id="c0_1_0" colspan="2" style="vertical-align:bottom;writing-mode:horizontal-tb"><span>in</span></td><td id="c0_1_1">hello world</td><th id="c0_1_2">hello world</th></tr><tr id="r0_2"><td id="c0_2_0" colspan="2" style="border:1px solid red"><span></span></td><th id="c0_2_1">in</th></tr></table></body></html>"#;
    let fresh = original.replace("<span></span>", r#"<span style="">new cell</span>"#);
    let inc = DomHandle::new(original, "https://test.example/");
    inc.set_viewport(400, 300);
    inc.resolve_layout();
    let span = query_selector_id(&inc, "#c0_2_0 span");
    inc.set_attribute(span, "style", "border:1px solid red");
    inc.resolve_layout();
    inc.set_node_text(span, "new cell");
    inc.resolve_layout();
    inc.set_attribute(span, "style", "");
    inc.resolve_layout();
    let fresh_dom = DomHandle::new(&fresh, "https://test.example/");
    fresh_dom.set_viewport(400, 300);
    fresh_dom.resolve_layout();
    assert_eq!(rect_of(&inc, "#c0_1_0"), rect_of(&fresh_dom, "#c0_1_0"));
    assert_eq!(
        rect_of(&inc, "#c0_1_0 span"),
        rect_of(&fresh_dom, "#c0_1_0 span")
    );
}

#[test]
fn body_table_internal_display_only_propagates_direction() {
    for display in [
        "table-row",
        "table-row-group",
        "table-column",
        "table-column-group",
        "table-header-group",
        "table-footer-group",
    ] {
        let html = format!(
            r#"<!DOCTYPE html><html id="h" style="writing-mode:vertical-rl;width:200px;height:100px"><body style="display:{display};margin:0;writing-mode:horizontal-tb"><div style="width:40px;height:20px"></div></body></html>"#
        );
        let dom = DomHandle::new(&html, "https://test.example/");
        dom.set_viewport(400, 300);
        dom.resolve_layout();
        assert_eq!(
            rect_of(&dom, "#h"),
            (200.0, 0.0, 200.0, 100.0),
            "{display} should not propagate writing-mode to root"
        );
    }

    let rtl = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="width:200px;height:100px;direction:ltr"><body style="display:table-row;margin:0;writing-mode:horizontal-tb;direction:rtl"></body></html>"#,
        "https://test.example/",
    );
    rtl.set_viewport(400, 300);
    rtl.resolve_layout();
    assert_eq!(rect_of(&rtl, "#h"), (200.0, 0.0, 200.0, 100.0));
}

#[test]
fn root_table_uses_propagated_body_writing_mode_and_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:vertical-rl;direction:rtl"><head><style>body{margin:0}</style></head><body id="b" style="margin:0;writing-mode:horizontal-tb;direction:ltr"><div id="a" style="width:60px;height:40px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#b"), (0.0, 0.0, 300.0, 40.0));
    assert_eq!(rect_of(&dom, "#a"), (0.0, 0.0, 60.0, 40.0));

    let vrl = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:horizontal-tb;direction:ltr"><head><style>body{margin:0}</style></head><body id="b" style="margin:0;writing-mode:vertical-rl"><div id="a" style="width:60px;height:40px"></div></body></html>"#,
        "https://test.example/",
    );
    vrl.set_viewport(400, 300);
    vrl.resolve_layout();
    assert_eq!(rect_of(&vrl, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&vrl, "#b"), (340.0, 0.0, 60.0, 200.0));
    assert_eq!(rect_of(&vrl, "#a"), (340.0, 0.0, 60.0, 40.0));
}

#[test]
fn root_table_row_direction_reaches_anonymous_cell() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html>
        <html id="h" style="display:table;width:300px;height:100px;direction:ltr">
          <body style="display:table-row-group;direction:ltr;margin:0">
            <div style="display:table-row;direction:rtl">
              <span id="x" style="display:inline-block;width:50px;height:10px"></span>
              <span id="y" style="display:inline-block;width:50px;height:10px"></span>
            </div>
          </body>
        </html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert!(rect_of(&dom, "#x").0 > rect_of(&dom, "#y").0);
}

#[test]
fn root_table_sibling_row_group_keeps_its_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:100px;direction:ltr"><body id="b" style="display:table-row-group;direction:rtl;margin:0"></body></html>"#,
        "https://test.example/",
    );
    let root = query_selector_id(&dom, "#h");
    let group = dom.create_element("div");
    assert!(dom.set_attribute(
        group,
        "style",
        "display:table-row-group;direction:ltr;margin:0"
    ));
    for id in ["x", "y"] {
        let span = dom.create_element("span");
        assert!(dom.set_attribute(span, "id", id));
        assert!(dom.set_attribute(span, "style", "display:inline-block;width:50px;height:10px"));
        assert!(dom.append_child_node(group, span));
    }
    assert!(dom.append_child_node(root, group));
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert!(rect_of(&dom, "#x").0 < rect_of(&dom, "#y").0);
}

#[test]
fn root_text_orientation_upright_keeps_propagated_body_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="writing-mode:vertical-rl;direction:ltr;text-orientation:upright;width:200px;height:100px;margin:0"><body id="b" style="display:block;writing-mode:vertical-rl;direction:rtl;text-orientation:mixed;margin:0"></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (200.0, 200.0, 200.0, 100.0));

    let table_row = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="writing-mode:vertical-rl;direction:ltr;text-orientation:upright;width:200px;height:100px;margin:0"><body id="b" style="display:table-row;direction:rtl;margin:0"></body></html>"#,
        "https://test.example/",
    );
    table_row.set_viewport(400, 300);
    table_row.resolve_layout();
    assert_eq!(rect_of(&table_row, "#h"), (200.0, 200.0, 200.0, 100.0));

    let table = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:vertical-rl;direction:ltr;text-orientation:upright;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row;margin:0;writing-mode:horizontal-tb;direction:rtl"><div id="a" style="width:60px;height:40px"></div></body></html>"#,
        "https://test.example/",
    );
    table.set_viewport(400, 300);
    table.resolve_layout();
    assert_eq!(rect_of(&table, "#h"), (100.0, 100.0, 300.0, 200.0));
    assert_eq!(rect_of(&table, "#b"), (100.0, 100.0, 300.0, 200.0));
    assert_eq!(rect_of(&table, "#a"), (340.0, 260.0, 60.0, 40.0));
}

#[test]
fn table_internal_body_upright_does_not_drop_propagated_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="width:200px;height:100px;direction:ltr"><body style="display:table-row;margin:0;writing-mode:vertical-rl;text-orientation:upright;direction:rtl"></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (200.0, 0.0, 200.0, 100.0));
}

#[test]
fn body_block_upright_keeps_propagated_rtl_direction_on_vertical_root() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="writing-mode:vertical-rl;direction:rtl;width:300px;height:200px"><body id="b" style="display:block;margin:0;writing-mode:vertical-rl;direction:rtl;text-orientation:upright"><div style="width:30px;height:10px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (100.0, 100.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#b"), (370.0, 100.0, 30.0, 200.0));
}

#[test]
fn root_table_row_group_writing_mode_does_not_apply() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:horizontal-tb;direction:ltr"><body style="display:table-row-group;margin:0;writing-mode:vertical-rl;direction:rtl"><div id="a" style="width:60px;height:40px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#a"), (340.0, 0.0, 60.0, 40.0));
}

#[test]
fn root_table_nested_row_group_anonymous_cells_keep_inherited_style() {
    let writing_mode = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:horizontal-tb;direction:ltr;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;writing-mode:vertical-rl;direction:rtl"><div id="g" style="display:table-row-group;direction:ltr"><div id="a" style="width:60px;height:40px"></div></div></body></html>"#,
        "https://test.example/",
    );
    writing_mode.set_viewport(400, 300);
    writing_mode.resolve_layout();
    assert_eq!(rect_of(&writing_mode, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&writing_mode, "#a"), (340.0, 0.0, 60.0, 40.0));

    let upright = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:vertical-rl;direction:ltr;text-orientation:upright;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;direction:ltr"><div id="g" style="display:table-row-group;direction:rtl"><div id="a" style="width:60px;height:40px"></div></div></body></html>"#,
        "https://test.example/",
    );
    upright.set_viewport(400, 300);
    upright.resolve_layout();
    assert_eq!(rect_of(&upright, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&upright, "#a"), (340.0, 0.0, 60.0, 40.0));

    let ltr = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:horizontal-tb;direction:ltr;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;writing-mode:vertical-rl;direction:ltr"><div id="g" style="display:table-row-group;direction:ltr"><div id="a" style="width:60px;height:40px"></div></div></body></html>"#,
        "https://test.example/",
    );
    ltr.set_viewport(400, 300);
    ltr.resolve_layout();
    assert_eq!(rect_of(&ltr, "#h"), (0.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&ltr, "#a"), (0.0, 0.0, 60.0, 40.0));

    let deep = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:horizontal-tb;direction:ltr;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;writing-mode:vertical-rl;direction:rtl"><div id="g" style="display:table-row-group;direction:ltr"><div id="r" style="display:table-row;direction:ltr"><div id="a" style="width:60px;height:40px"></div></div></div></body></html>"#,
        "https://test.example/",
    );
    deep.set_viewport(400, 300);
    deep.resolve_layout();
    assert_eq!(rect_of(&deep, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&deep, "#a"), (340.0, 0.0, 60.0, 40.0));
}

#[test]
fn root_table_nested_sideways_lr_inline_spans_keep_ltr_base_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:sideways-lr;direction:ltr;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;writing-mode:horizontal-tb;direction:ltr;line-height:0;font-size:0"><div id="g" style="display:table-row-group;direction:ltr;margin:0"><div id="r" style="display:table-row;direction:ltr;margin:0"><span id="x" style="display:inline-block;width:50px;height:10px"></span><span id="y" style="display:inline-block;width:50px;height:10px"></span></div></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#x").0, 0.0);
    assert_eq!(rect_of(&dom, "#y").0, 0.0);
    assert!(rect_of(&dom, "#x").1 > rect_of(&dom, "#y").1);
}

#[test]
fn non_root_sideways_lr_mutation_rebuilds_inline_base_direction() {
    let initial = r#"<!doctype html><html style="margin:0;font-size:0;line-height:0"><body style="margin:0"><div id="c" style="width:200px;height:100px;writing-mode:horizontal-tb;direction:ltr"><span id="s" style="display:inline-block;width:30px;height:10px"></span><span id="t" style="display:inline-block;width:20px;height:10px"></span></div></body></html>"#;
    let updated = initial.replace(
        "writing-mode:horizontal-tb;direction:ltr",
        "writing-mode:sideways-lr;direction:ltr",
    );
    let dom = DomHandle::new(initial, "https://test.example/");
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let c = query_selector_id(&dom, "#c");
    dom.set_attribute(
        c,
        "style",
        "width:200px;height:100px;writing-mode:sideways-lr;direction:ltr",
    );
    dom.resolve_layout();

    let fresh = DomHandle::new(&updated, "https://test.example/");
    fresh.set_viewport(400, 300);
    fresh.resolve_layout();
    assert_eq!(rect_of(&dom, "#s"), (0.0, 90.0, 30.0, 10.0));
    assert_eq!(rect_of(&dom, "#s"), rect_of(&fresh, "#s"));
    assert_eq!(rect_of(&dom, "#t"), rect_of(&fresh, "#t"));
}

#[test]
fn table_row_sideways_lr_does_not_flip_descendant_inline_direction() {
    let dom = DomHandle::new(
        r#"<!doctype html><html style="margin:0;font-size:0;line-height:0"><body style="margin:0"><div id="c" style="writing-mode:vertical-lr;direction:ltr;width:200px;height:100px"><div id="r" style="display:table-row;writing-mode:sideways-lr;direction:ltr"><div id="a" style="width:60px;height:40px"></div><span id="s" style="display:inline-block;width:30px;height:10px"></span><span id="t" style="display:inline-block;width:20px;height:10px"></span></div></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#s"), (60.0, 0.0, 30.0, 10.0));
    // Vertical baseline x-alignment of the narrower box is separate.
    let t = rect_of(&dom, "#t");
    assert_eq!((t.1, t.2, t.3), (10.0, 20.0, 10.0));
}

#[test]
fn vertical_computed_width_and_height_are_physical() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="writing-mode:vertical-rl;width:200px;height:100px"><body style="display:none;margin:0;writing-mode:horizontal-tb"></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let h = query_selector_id(&dom, "#h");
    assert_eq!(dom.computed_style_value(h, "width"), Some("200px".into()));
    assert_eq!(dom.computed_style_value(h, "height"), Some("100px".into()));

    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="writing-mode:vertical-rl;width:200px;height:100px"><body style="display:contents;margin:0;writing-mode:horizontal-tb"><div id="a" style="width:40px;height:20px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let h = query_selector_id(&dom, "#h");
    let a = query_selector_id(&dom, "#a");
    assert_eq!(dom.computed_style_value(h, "width"), Some("200px".into()));
    assert_eq!(dom.computed_style_value(h, "height"), Some("100px".into()));
    assert_eq!(dom.computed_style_value(a, "width"), Some("40px".into()));
    assert_eq!(dom.computed_style_value(a, "height"), Some("20px".into()));
}

#[test]
fn sideways_lr_rtl_inline_content_starts_at_top() {
    let plain = DomHandle::new(
        r#"<!DOCTYPE html><html><body style="margin:0"><div id="c" style="width:200px;height:100px;writing-mode:sideways-lr;direction:rtl"><span id="s" style="display:inline-block;width:30px;height:10px"></span></div></body></html>"#,
        "https://test.example/",
    );
    plain.set_viewport(400, 300);
    plain.resolve_layout();
    assert_eq!(rect_of(&plain, "#s"), (0.0, 0.0, 30.0, 10.0));

    let ltr = DomHandle::new(
        r#"<!DOCTYPE html><html><body style="margin:0"><div id="c" style="width:200px;height:100px;writing-mode:sideways-lr;direction:ltr"><span id="s" style="display:inline-block;width:30px;height:10px"></span></div></body></html>"#,
        "https://test.example/",
    );
    ltr.set_viewport(400, 300);
    ltr.resolve_layout();
    assert_eq!(rect_of(&ltr, "#s"), (0.0, 90.0, 30.0, 10.0));

    let upright = DomHandle::new(
        r#"<!DOCTYPE html><html><body style="margin:0"><div id="c" style="width:200px;height:100px;writing-mode:vertical-rl;direction:rtl;text-orientation:upright;line-height:0;font-size:0"><span id="x" style="display:inline-block;width:30px;height:10px"></span><span id="y" style="display:inline-block;width:30px;height:10px"></span></div></body></html>"#,
        "https://test.example/",
    );
    upright.set_viewport(400, 300);
    upright.resolve_layout();
    assert_eq!(rect_of(&upright, "#x"), (170.0, 90.0, 30.0, 10.0));
    assert_eq!(rect_of(&upright, "#y"), (170.0, 80.0, 30.0, 10.0));

    let root = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:300px;height:150px;writing-mode:horizontal-tb;direction:ltr"><body id="b" style="margin:0;display:inline;writing-mode:sideways-lr;direction:rtl"><div id="a" style="width:40px;height:20px"></div></body></html>"#,
        "https://test.example/",
    );
    root.set_viewport(400, 300);
    root.resolve_layout();
    assert_eq!(rect_of(&root, "#h"), (0.0, 0.0, 300.0, 150.0));
    assert_eq!(rect_of(&root, "#b"), (0.0, 0.0, 40.0, 20.0));
    assert_eq!(rect_of(&root, "#a"), (0.0, 0.0, 40.0, 20.0));
}

#[test]
fn root_table_direct_row_children_use_root_effective_writing_mode() {
    let writing_mode = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:horizontal-tb;direction:ltr;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;writing-mode:vertical-rl;direction:rtl"><div id="r" style="display:table-row;direction:ltr"><div id="a" style="width:60px;height:40px"></div></div></body></html>"#,
        "https://test.example/",
    );
    writing_mode.set_viewport(400, 300);
    writing_mode.resolve_layout();
    assert_eq!(rect_of(&writing_mode, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&writing_mode, "#a"), (100.0, 0.0, 60.0, 40.0));

    let upright = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;width:300px;height:200px;writing-mode:vertical-rl;direction:ltr;text-orientation:upright;margin:0"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row-group;margin:0;direction:ltr"><div id="r" style="display:table-row;direction:rtl"><div id="a" style="width:60px;height:40px"></div></div></body></html>"#,
        "https://test.example/",
    );
    upright.set_viewport(400, 300);
    upright.resolve_layout();
    assert_eq!(rect_of(&upright, "#h"), (100.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&upright, "#a"), (340.0, 160.0, 60.0, 40.0));
}

#[test]
fn root_writing_mode_mutation_physicalises_new_axes() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:200px;height:120px;writing-mode:vertical-rl;direction:rtl"><body style="margin:0;width:100px;height:60px;display:table-row;writing-mode:horizontal-tb;direction:ltr"><div id="a" style="width:30px;height:20px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (200.0, 0.0, 200.0, 120.0));
    let root = query_selector_id(&dom, "#h");
    dom.set_attribute(
        root,
        "style",
        "margin:0;width:200px;height:120px;writing-mode:vertical-lr;direction:rtl",
    );
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 200.0, 120.0));
}

#[test]
fn root_inline_upright_rtl_keeps_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:300px;height:200px;writing-mode:vertical-rl;direction:rtl;text-orientation:upright;line-height:0;font-size:0"><body style="margin:0;display:contents"><span id="x" style="display:inline-block;width:30px;height:10px"></span><span id="y" style="display:inline-block;width:30px;height:10px"></span></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (100.0, 100.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#x"), (370.0, 290.0, 30.0, 10.0));
    assert_eq!(rect_of(&dom, "#y"), (370.0, 280.0, 30.0, 10.0));
}

#[test]
fn root_inline_writing_mode_mutation_rebuilds_base_direction() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:300px;height:200px;writing-mode:vertical-rl;direction:ltr;line-height:0;font-size:0"><body style="margin:0;display:contents"><span id="x" style="display:inline-block;width:30px;height:10px"></span><span id="y" style="display:inline-block;width:30px;height:10px"></span></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let root = query_selector_id(&dom, "#h");
    dom.set_attribute(
        root,
        "style",
        "margin:0;width:300px;height:200px;writing-mode:sideways-lr;direction:ltr;line-height:0;font-size:0",
    );
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 100.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#x"), (0.0, 290.0, 30.0, 10.0));
    assert_eq!(rect_of(&dom, "#y"), (0.0, 280.0, 30.0, 10.0));
}

#[test]
fn root_table_dynamic_writing_mode_rebuilds_auto_size() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;border-spacing:0;margin:0;writing-mode:horizontal-tb;direction:ltr;font-size:16px;line-height:20px"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row;margin:0;writing-mode:horizontal-tb;direction:ltr;font-size:0;line-height:0"><span id="s" style="display:inline-block;width:30px;height:20px"></span></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let root = query_selector_id(&dom, "#h");
    dom.set_attribute(
        root,
        "style",
        "display:table;border-spacing:0;margin:0;writing-mode:vertical-rl;direction:ltr;font-size:16px;line-height:20px",
    );
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (370.0, 0.0, 30.0, 20.0));
    assert_eq!(rect_of(&dom, "#b"), (370.0, 0.0, 30.0, 20.0));
    assert_eq!(rect_of(&dom, "#s"), (370.0, 0.0, 30.0, 20.0));
}

#[test]
fn root_table_vertical_resize_repositions_root() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="display:table;margin:0;width:300px;height:200px;writing-mode:vertical-rl;direction:ltr"><head><style>body{margin:0}</style></head><body id="b" style="display:table-row;writing-mode:horizontal-tb;direction:ltr"><span id="s" style="display:inline-block;width:20px;height:10px"></span></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    dom.set_viewport(363, 362);
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (63.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#b"), (63.0, 0.0, 300.0, 200.0));
    assert_eq!(rect_of(&dom, "#s"), (343.0, 0.0, 20.0, 10.0));
}

#[test]
fn root_wm_change_after_dropping_inline_root_does_not_panic() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:200px;height:100px;writing-mode:vertical-rl;direction:ltr"><body style="margin:0"><p id="p" style="margin:0">hello</p></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    assert!(dom.drop_node(query_selector_id(&dom, "#p")));
    let root = query_selector_id(&dom, "#h");
    dom.set_attribute(
        root,
        "style",
        "margin:0;width:200px;height:100px;writing-mode:horizontal-tb;direction:ltr",
    );
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 200.0, 100.0));
}

#[test]
fn root_wm_change_with_anonymous_inline_root_does_not_panic() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:300px;height:200px;writing-mode:vertical-rl;direction:ltr;font-size:16px;line-height:20px"><body id="b" style="margin:0">text<div id="a" style="width:40px;height:20px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(400, 300);
    dom.resolve_layout();
    let root = query_selector_id(&dom, "#h");
    dom.set_attribute(
        root,
        "style",
        "margin:0;width:300px;height:200px;writing-mode:vertical-lr;direction:ltr;font-size:16px;line-height:20px",
    );
    dom.resolve_layout();
    assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 300.0, 200.0));
}

#[test]
fn container_type_blocks_root_direction_propagation() {
    for html in [
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:300px;height:200px;direction:ltr;container-type:inline-size"><body id="b" style="margin:0;width:100px;height:60px;direction:rtl"><div id="a" style="width:40px;height:20px"></div></body></html>"#,
        r#"<!DOCTYPE html><html id="h" style="margin:0;width:300px;height:200px;direction:ltr"><body id="b" style="margin:0;width:100px;height:60px;direction:rtl;container-type:inline-size"><div id="a" style="width:40px;height:20px"></div></body></html>"#,
    ] {
        let dom = DomHandle::new(html, "https://test.example/");
        dom.set_viewport(400, 300);
        dom.resolve_layout();
        assert_eq!(rect_of(&dom, "#h"), (0.0, 0.0, 300.0, 200.0));
        assert_eq!(rect_of(&dom, "#b"), (0.0, 0.0, 100.0, 60.0));
        assert_eq!(rect_of(&dom, "#a"), (60.0, 0.0, 40.0, 20.0));
    }
}

#[test]
fn empty_table_aspect_ratio_and_max_height_matches_grid_sizing() {
    let cases = [
        (
            r#"<table id="t" style="height:50px;max-height:30px;aspect-ratio:2;border-spacing:0"><tbody></tbody></table>"#,
            (60.0, 30.0),
        ),
        (
            r#"<table id="t" style="width:auto;position:absolute;writing-mode:vertical-lr;aspect-ratio:2;border-spacing:2px"><tbody></tbody></table>"#,
            (8.0, 4.0),
        ),
        (
            r#"<div style="display:flex;width:200px;height:80px;align-items:baseline"><table id="t" style="display:table;max-width:50%;border-spacing:4px;aspect-ratio:1/2"><tbody></tbody></table></div>"#,
            (8.0, 16.0),
        ),
        (
            r#"<table id="t" style="height:10px;padding:5px;box-sizing:content-box;aspect-ratio:1/2;border-spacing:0"><tbody></tbody></table>"#,
            (15.0, 20.0),
        ),
        (
            r#"<table id="t" style="width:50%;max-height:30px;aspect-ratio:3/4;border-spacing:0"><tbody></tbody></table>"#,
            (23.0, 30.0),
        ),
    ];
    for (body, (exp_w, exp_h)) in cases {
        let html = format!(r#"<!DOCTYPE html><html><body style="margin:0">{body}</body></html>"#);
        let dom = DomHandle::new(&html, "https://test.example/");
        dom.set_viewport(800, 600);
        dom.resolve_layout();
        let (_, _, w, h) = rect_of(&dom, "#t");
        assert_eq!((w, h), (exp_w, exp_h), "empty table mismatch for {body}");
    }
}

#[test]
fn table_internal_writing_mode_does_not_swap_computed_logical_sizes() {
    let dom = DomHandle::new(
        r#"<!doctype html><html style="margin:0"><body style="margin:0;display:table-row-group;writing-mode:vertical-rl"><div id="a" style="width:50px;height:20px"></div><div id="b" style="width:30px;height:10px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 743);
    dom.resolve_layout();
    let a = query_selector_id(&dom, "#a");
    let b = query_selector_id(&dom, "#b");
    assert_eq!(
        dom.computed_style_value(a, "inline-size"),
        Some("50px".into())
    );
    assert_eq!(
        dom.computed_style_value(a, "block-size"),
        Some("20px".into())
    );
    assert_eq!(
        dom.computed_style_value(b, "inline-size"),
        Some("30px".into())
    );
    assert_eq!(
        dom.computed_style_value(b, "block-size"),
        Some("10px".into())
    );

    let tr = DomHandle::new(
        r#"<!doctype html><html style="margin:0"><body style="margin:0"><table><tr style="writing-mode:vertical-rl"><td style="padding:0"><span id="s" style="display:inline-block;width:12px;height:8px"></span></td></tr></table></body></html>"#,
        "https://test.example/",
    );
    tr.set_viewport(800, 600);
    tr.resolve_layout();
    let s = query_selector_id(&tr, "#s");
    assert_eq!(
        tr.computed_style_value(s, "inline-size"),
        Some("12px".into())
    );
    assert_eq!(tr.computed_style_value(s, "block-size"), Some("8px".into()));
}

#[test]
fn vertical_table_descendant_keeps_vertical_computed_logical_sizes() {
    let dom = DomHandle::new(
        r#"<!doctype html><html style="margin:0;writing-mode:vertical-rl"><body style="margin:0"><table><tr><td style="padding:0"><div id="d" style="width:12px;height:8px"></div></td></tr></table></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let d = query_selector_id(&dom, "#d");
    assert_eq!(
        dom.computed_style_value(d, "inline-size"),
        Some("8px".into())
    );
    assert_eq!(
        dom.computed_style_value(d, "block-size"),
        Some("12px".into())
    );
}

#[test]
fn explicit_writing_mode_descendant_of_table_internal_keeps_vertical_sizes() {
    let dom = DomHandle::new(
        r#"<!doctype html><html style="margin:0"><body style="margin:0;display:table-row-group;writing-mode:vertical-rl"><div id="x" style="writing-mode:vertical-rl"><span id="y" style="display:inline-block;font-size:0;line-height:0"><i style="display:inline-block;width:10px;height:10px"></i><i style="display:inline-block;width:10px;height:10px"></i></span></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let y = query_selector_id(&dom, "#y");
    assert_eq!(
        dom.computed_style_value(y, "inline-size"),
        Some("20px".into())
    );
    assert_eq!(
        dom.computed_style_value(y, "block-size"),
        Some("10px".into())
    );
}

#[test]
fn display_contents_ancestor_table_internal_keeps_stylo_effective_mode() {
    let dom = DomHandle::new(
        r#"<!doctype html><html style="margin:0;writing-mode:vertical-rl"><body style="margin:0;display:contents;writing-mode:horizontal-tb"><div style="display:table-row"><div id="d" style="width:12px;height:8px"></div></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let d = query_selector_id(&dom, "#d");
    assert_eq!(
        dom.computed_style_value(d, "inline-size"),
        Some("8px".into())
    );
    assert_eq!(
        dom.computed_style_value(d, "block-size"),
        Some("12px".into())
    );
}

#[test]
fn table_internal_body_margin_logical_sides_match_horizontal_axes() {
    let dom = DomHandle::new(
        r#"<!doctype html><html style="margin:0"><body style="margin:0;display:table-row-group;writing-mode:vertical-rl"><div id="a" style="width:50px;height:20px;margin-top:5px;margin-right:7px;margin-bottom:9px;margin-left:11px"></div></body></html>"#,
        "https://test.example/",
    );
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let a = query_selector_id(&dom, "#a");
    assert_eq!(
        dom.computed_style_value(a, "inline-size"),
        Some("50px".into())
    );
    assert_eq!(
        dom.computed_style_value(a, "block-size"),
        Some("20px".into())
    );
    assert_eq!(
        dom.computed_style_value(a, "margin-block-start"),
        Some("5px".into())
    );
    assert_eq!(
        dom.computed_style_value(a, "margin-inline-start"),
        Some("11px".into())
    );
}

#[test]
fn ascii_line_break_matches_icu4x_exhaustively() {
    // Representative for every UAX #14 class handled by `parley_engine::ascii_lb`.
    const REPS: &[char] = &[
        '\n', ' ', 'a', '5', '.', '!', '}', ')', '(', '-', '/', '|', '$', '%', '"', '\u{00A0}',
    ];
    let mut fast = Vec::new();
    let mut icu = Vec::new();
    let mut buf = String::with_capacity(16);
    let mut icu_buf = String::with_capacity(20);
    let mut mismatches = 0usize;
    let mut first = Vec::new();

    // Check all 1..=4 token combinations (69,904 cases) against ICU4X via a `\n—` sentinel.
    for len in 1..=4usize {
        let total = REPS.len().pow(len as u32);
        for mut code in 0..total {
            buf.clear();
            for _ in 0..len {
                buf.push(REPS[code % REPS.len()]);
                code /= REPS.len();
            }
            parley::fill_ascii_soft_wraps(&buf, &mut fast);
            icu_buf.clear();
            icu_buf.push_str(&buf);
            icu_buf.push_str("\n\u{2014}");
            parley::fill_ascii_soft_wraps(&icu_buf, &mut icu);
            if fast.as_slice() != &icu[..buf.len()] {
                mismatches += 1;
                if first.len() < 15 {
                    first.push((buf.clone(), fast.clone(), icu[..buf.len()].to_vec()));
                }
            }
        }
    }
    assert_eq!(
        mismatches, 0,
        "{mismatches} ASCII line-break mismatches vs ICU4X: {first:?}"
    );
}
