// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! An animated native iframe subdocument must advance on parent frames that have no damage.

#![cfg(test)]

use ::style::properties::LonghandId;

use crate::DomHandle;

const IFRAME_HTML: &str = r#"<!doctype html>
<style>
  html, body { margin: 0 }
  iframe { border: 0; display: block; width: 100px; height: 100px }
</style>
<iframe sandbox srcdoc="
  <style>
    html, body { margin: 0 }
    @keyframes fade { from { opacity: 0 } to { opacity: 1 } }
    div { width: 100px; height: 100px; background: red; animation: fade 2s linear forwards }
  </style>
  <div id='box'></div>"></iframe>"#;

fn child_opacity(dom: &DomHandle) -> f32 {
    let doc = dom.doc.borrow();
    let iframe = doc
        .query_selector("iframe")
        .unwrap()
        .expect("iframe exists");
    let subdoc = doc.subdoc(iframe).expect("iframe subdocument loaded");
    let sub = subdoc.inner();
    let div = sub
        .query_selector("#box")
        .unwrap()
        .expect("child div exists");
    let node = sub.get_node(div).expect("child node exists");
    let styles = node.primary_styles().expect("child div has primary styles");
    let mut out = String::new();
    styles
        .computed_or_resolved_value(LonghandId::Opacity, None, &mut out)
        .expect("opacity serializes");
    out.parse().expect("opacity is a number")
}

fn origin_pixel(dom: &DomHandle) -> [u8; 4] {
    let mut doc = dom.doc.borrow_mut();
    let png = crate::paint::screenshot::paint_document_to_image(
        &mut doc,
        100,
        100,
        crate::paint::screenshot::ImageFormat::Png,
        80,
    )
    .expect("paint succeeds");
    let decoder = png::Decoder::new(std::io::Cursor::new(png));
    let mut reader = decoder.read_info().expect("png info");
    let mut pixels = vec![0u8; reader.output_buffer_size().expect("pixel buffer size")];
    let _info = reader.next_frame(&mut pixels).expect("png frame");
    [pixels[0], pixels[1], pixels[2], pixels[3]]
}

fn advance(dom: &DomHandle, seconds: f64) -> ::style::selector_parser::RestyleDamage {
    let mut doc = dom.doc.borrow_mut();
    doc.resolve(seconds);
    let damage = doc.last_resolve_damage();
    doc.take_damage_summary();
    damage
}

#[test]
fn animated_iframe_subdocument_advances_without_parent_damage() {
    crate::style::cssom::init_style_prefs();
    let dom = DomHandle::new(IFRAME_HTML, "https://test.example/");
    let initial_damage = advance(&dom, 0.0);
    assert!(
        !initial_damage.is_empty(),
        "the first resolve normally damages the parent tree"
    );
    assert!(
        dom.doc.borrow().has_active_animations(),
        "the child animation must mark the parent as animating"
    );
    let start = child_opacity(&dom);
    assert!(start < 0.05, "child starts transparent, got {start}");
    let start_pixel = origin_pixel(&dom);

    let mid_damage = advance(&dom, 1.0);
    assert!(
        mid_damage.is_empty(),
        "the parent must have no local damage on the animation tick: {mid_damage:?}"
    );
    let mid = child_opacity(&dom);
    assert!(
        (mid - 0.5).abs() < 0.05,
        "child opacity at the 1s midpoint must be ~0.5, got {mid}"
    );
    let mid_pixel = origin_pixel(&dom);

    let end_damage = advance(&dom, 2.0);
    assert!(
        end_damage.is_empty(),
        "the parent must have no local damage on the final tick: {end_damage:?}"
    );
    let end = child_opacity(&dom);
    assert!(
        (end - 1.0).abs() < 0.02,
        "child opacity at the 2s final frame must be ~1.0, got {end}"
    );
    let end_pixel = origin_pixel(&dom);

    assert!(
        start_pixel[1] > 240 && start_pixel[2] > 240,
        "opacity 0 child leaves the background white: {start_pixel:?}"
    );
    assert!(
        mid_pixel[0] > 200 && mid_pixel[1] < 200 && mid_pixel[1] > 60,
        "opacity ~0.5 child blends red over white: {mid_pixel:?}"
    );
    assert!(
        end_pixel[0] > 200 && end_pixel[1] < 20 && end_pixel[2] < 20,
        "opacity 1 child paints solid red: {end_pixel:?}"
    );
    assert!(
        !dom.doc.borrow().has_active_animations(),
        "a finished child animation must stop reporting the parent as animating"
    );
    assert!(
        !dom.doc.borrow().is_animating(),
        "a finished child animation must let the parent go idle"
    );
}
