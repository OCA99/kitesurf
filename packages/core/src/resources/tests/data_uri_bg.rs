#![cfg(test)]
// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

use crate::DomHandle;

#[test]
fn data_uri_background_reaches_image_slot() {
    let html = r##"<!DOCTYPE html>
<html><head><style>
  .d { width: 60px; height: 60px;
       background-image: url(data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR4nGM8ISfHAANMDEgANwcANHYBDK9qubUAAAAASUVORK5CYII=);
       background-size: cover; }
</style></head><body><div class="d"></div></body></html>"##;
    let dom = DomHandle::new(html, "https://test.example/");
    dom.resolve_layout();
    let report = dom.debug_dump_background_images();
    eprintln!("=== {}", report);
    assert!(
        report.contains("Some"),
        "data: background never loaded: {report}"
    );
}

#[test]
fn discover_pending_images_drains_data_uri_backgrounds() {
    let html = r##"<!DOCTYPE html>
<html><head><style>
  .d { width: 60px; height: 60px;
       background-image: url(data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR4nGM8ISfHAANMDEgANwcANHYBDK9qubUAAAAASUVORK5CYII=);
       background-size: cover; }
</style></head><body><div class="d"></div></body></html>"##;
    let dom = DomHandle::new(html, "https://test.example/");
    let pending = dom.discover_pending_images();
    assert_eq!(
        pending, 0,
        "data: bg-image still pending after discovery — the JS drain would stall its full cap"
    );
    assert_eq!(
        dom.resolve_counts()[0],
        1,
        "data:image background must not trigger a second full layout resolve"
    );
    dom.pump_resource_messages();
    dom.resolve_layout();
    assert_eq!(
        dom.resolve_counts()[0],
        1,
        "empty pump_resource_messages must not re-resolve layout"
    );
}

#[test]
fn data_uri_background_paints() {
    let html = r##"<!DOCTYPE html>
<html><head><style>
  body { margin: 0; }
  .d { width: 60px; height: 60px;
       background-image: url(data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR4nGM8ISfHAANMDEgANwcANHYBDK9qubUAAAAASUVORK5CYII=); }
  .e { width: 60px; height: 60px; background-size: cover;
       background-image: url(data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR4nGM8ISfHAANMDEgANwcANHYBDK9qubUAAAAASUVORK5CYII=); }
</style></head><body><div class="d"></div><div class="e"></div></body></html>"##;
    let png =
        crate::paint::screenshot::ks_render_html_to_png(html, "https://test.example/", 200, 200);
    assert!(!png.is_empty(), "render produced no bytes");
    let decoder = png::Decoder::new(std::io::Cursor::new(&png[..]));
    let mut reader = decoder.read_info().expect("png info");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("buf size")];
    let info = reader.next_frame(&mut buf).expect("png frame");
    let stride = info.line_size;
    let px = &buf[30 * stride + 30 * 4..30 * stride + 30 * 4 + 3];
    let px2 = &buf[90 * stride + 30 * 4..90 * stride + 30 * 4 + 3];
    eprintln!(
        "plain bg pixel at 30,30 = {:?} | cover bg pixel at 30,90 = {:?}",
        px, px2
    );
    assert!(
        !(px[0] > 240 && px[1] > 240 && px[2] > 240),
        "div region is white — data: background did not paint (px={px:?})"
    );
}

#[test]
fn data_uri_bg_step_by_step() {
    use blitz_dom::DocumentConfig;
    use blitz_html::{HtmlDocument, HtmlProvider};
    use blitz_traits::shell::{ColorScheme, Viewport};
    use std::sync::Arc;
    let html = r##"<!DOCTYPE html>
<html><head><style>
  body { margin: 0; }
  .d { width: 60px; height: 60px;
       background-image: url(data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR4nGM8ISfHAANMDEgANwcANHYBDK9qubUAAAAASUVORK5CYII=);
       background-size: cover; }
</style></head><body><div class="d"></div></body></html>"##;
    let net_provider = Arc::new(crate::resources::net::KitesurfNetProvider::new());
    let mut document = HtmlDocument::from_html(
        html,
        DocumentConfig {
            base_url: Some("https://test.example/".to_string()),
            html_parser_provider: Some(Arc::new(HtmlProvider)),
            net_provider: Some(net_provider),
            viewport: Some(Viewport::new(200, 200, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    let dump = |doc: &blitz_dom::BaseDocument, tag: &str| {
        let mut n_some = 0;
        let mut n_none = 0;
        for (_, node) in doc.tree().iter() {
            let Some(el) = node.element_data() else {
                continue;
            };
            for d in el.background_images().iter().flatten() {
                if matches!(d.image, blitz_dom::node::ImageData::None) {
                    n_none += 1
                } else {
                    n_some += 1
                }
            }
        }
        eprintln!("[{tag}] bg slots: {n_some} LOADED / {n_none} placeholder");
        n_some
    };
    document.as_mut().handle_messages();
    dump(document.as_ref(), "after parse+drain");
    document.as_mut().resolve(0.0);
    dump(document.as_ref(), "after resolve 1");
    document.as_mut().handle_messages();
    dump(document.as_ref(), "after drain 2");
    document.as_mut().resolve(0.0);
    let n = dump(document.as_ref(), "after resolve 2");
    assert!(n > 0, "no background image slot filled");
}

#[test]
fn backgrounds_without_a_url_keep_no_image_storage() {
    let html = r##"<!DOCTYPE html>
<html><head><style>
  .d { width: 60px; height: 60px;
       background-image: url(data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAFElEQVR4nGM8ISfHAANMDEgANwcANHYBDK9qubUAAAAASUVORK5CYII=); }
  .g { background-image: linear-gradient(red, blue); }
</style></head><body><p>a</p><p class="g">b</p><div id="d" class="d"></div></body></html>"##;
    let dom = DomHandle::new(html, "https://test.example/");
    dom.resolve_layout();
    let report = dom.debug_dump_background_images();
    assert_eq!(
        report.lines().count(),
        1,
        "only the url layer needs storage: {report}"
    );
    assert!(report.contains("Some"), "{report}");

    let holder = dom.query_selector("#d").unwrap();
    dom.set_attribute(holder as u32, "class", "");
    dom.resolve_layout();
    let after_removal = dom.debug_dump_background_images();
    assert!(
        after_removal.is_empty(),
        "a removed image kept its slot: {after_removal}"
    );
}

#[test]
fn data_uri_img_lays_out_after_clean_settle_pass() {
    let html = r##"<!DOCTYPE html>
<html><body style="margin:0">
<img id="i" src="data:image/svg+xml,%3Csvg%20xmlns%3D%27http%3A//www.w3.org/2000/svg%27%20width%3D%2760%27%20height%3D%2740%27%3E%3Crect%20width%3D%2760%27%20height%3D%2740%27%20fill%3D%27red%27/%3E%3C/svg%3E">
</body></html>"##;
    let dom = DomHandle::new(html, "https://test.example/");
    dom.layout_dirty.set(false);
    let pending = dom.discover_pending_images();
    assert_eq!(pending, 0, "data: image remained pending after discovery");
    let img = dom.query_selector("#i").expect("img") as u32;
    let doc = dom.doc_for_test().borrow();
    let node = doc
        .as_ref()
        .get_node(crate::blitz_node_id(img))
        .expect("img node");
    let layout = node.final_layout();
    assert!(
        (layout.size.width - 60.0).abs() < 0.5 && (layout.size.height - 40.0).abs() < 0.5,
        "data: SVG img box was {}x{}",
        layout.size.width,
        layout.size.height
    );
}

#[test]
fn discover_pending_images_relayouts_after_sync_data_font_delivery() {
    let html = r#"<!DOCTYPE html>
<html><head><style>
  @font-face { font-family: "SyncFace"; src: url(data:font/woff2;base64,AA==); }
  #s { width: 20px; height: 10px; font-family: "SyncFace", serif; }
</style></head><body><div id="s">hello</div></body></html>"#;
    let dom = DomHandle::new(html, "https://test.example/");
    dom.set_viewport(200, 200);
    let s = dom.query_selector("#s").expect("div") as u32;
    assert!(dom.ink_rect(s).is_some(), "div has a box");
    assert_eq!(
        dom.resolve_counts()[0],
        1,
        "the geometry read runs one standalone resolve"
    );
    assert!(
        !dom.layout_dirty.get(),
        "the standalone resolve left layout clean"
    );
    let pending = dom.discover_pending_images();
    assert_eq!(pending, 0);
    assert_eq!(
        dom.resolve_counts()[0],
        2,
        "a sync data: font delivery queued before discovery must force relayout"
    );
}

#[test]
fn resolve_until_images_settle_without_sync_delivery_does_not_relayout() {
    let html = r#"<!DOCTYPE html><html><body><div id="s" style="width:20px;height:10px">hello</div></body></html>"#;
    let dom = DomHandle::new(html, "https://test.example/");
    dom.set_viewport(200, 200);
    let s = dom.query_selector("#s").expect("div") as u32;
    assert!(dom.ink_rect(s).is_some(), "div has a box");
    assert_eq!(dom.resolve_counts()[0], 1);
    dom.resolve_until_images_settle();
    assert_eq!(
        dom.resolve_counts()[0],
        1,
        "no sync delivery and clean layout must not relayout"
    );
}

#[test]
fn pump_resource_messages_dirties_layout_only_when_messages_arrive() {
    let dom = DomHandle::new(
        "<!DOCTYPE html><html><head></head><body><p id=\"p\">x</p></body></html>",
        "https://test.example/",
    );
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], 1);

    let head = dom.query_selector("head").unwrap() as u32;
    let link = dom.create_element("link");
    assert!(dom.set_attribute(link, "rel", "stylesheet"));
    assert!(dom.set_attribute(link, "href", "data:text/css,p{color:rgb(7,8,9)}"));
    assert!(dom.append_child_node(head, link));
    dom.layout_dirty.set(false);

    dom.pump_resource_messages();
    dom.resolve_layout();
    assert_eq!(
        dom.resolve_counts()[0],
        2,
        "drained resource message must mark layout dirty"
    );
    let p = dom.query_selector("#p").unwrap() as u32;
    assert_eq!(
        dom.computed_style_value(p, "color").as_deref(),
        Some("rgb(7, 8, 9)")
    );
}
