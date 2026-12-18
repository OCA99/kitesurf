// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

#![cfg(test)]

use crate::DomHandle;

fn red(width: u32, height: u32) -> Vec<u8> {
    [255, 0, 0, 255].repeat((width * height) as usize)
}

fn draw(dom: &DomHandle, canvas: u32, source: u32) -> Vec<u8> {
    let ops = format!(
        r#"[{{"o":"resize","a":[2,1]}},{{"o":"drawImage","s":"img","id":{source},"oc":true,"a":[0,0,2,1,0,0,2,1]}}]"#
    );
    dom.canvas_apply_ops(canvas, &ops);
    dom.canvas_get_image_data(canvas, 0, 0, 1, 1)
}

#[test]
fn a_canvas_does_not_draw_an_iframe_framebuffer() {
    let dom = DomHandle::new(
        "<!doctype html><iframe width=2 height=1></iframe><canvas width=2 height=1></canvas>",
        "https://page.test/",
    );
    let iframe = dom.query_selector("iframe").unwrap() as u32;
    let canvas = dom.query_selector("canvas").unwrap() as u32;
    assert_eq!(dom.set_iframe_image(iframe, 2, 1, &red(2, 1)), 1);
    assert_eq!(draw(&dom, canvas, iframe), vec![0, 0, 0, 0]);
}

#[test]
fn a_canvas_still_draws_another_canvas() {
    let dom = DomHandle::new(
        "<!doctype html><canvas id=a width=2 height=1></canvas><canvas id=b width=2 height=1></canvas>",
        "https://page.test/",
    );
    let a = dom.query_selector("#a").unwrap() as u32;
    let b = dom.query_selector("#b").unwrap() as u32;
    dom.canvas_apply_ops(a, r#"[{"o":"resize","a":[2,1]},{"o":"fillStyle","g":{"k":"color","c":"red"}},{"o":"fillRect","a":[0,0,2,1]}]"#);
    let ops = format!(
        r#"[{{"o":"resize","a":[2,1]}},{{"o":"drawImage","s":"canvas","id":{a},"a":[0,0,2,1,0,0,2,1]}}]"#
    );
    dom.canvas_apply_ops(b, &ops);
    assert_eq!(
        dom.canvas_get_image_data(b, 0, 0, 1, 1),
        vec![255, 0, 0, 255]
    );
}

#[test]
fn set_iframe_image_matching_resolved_box_skips_relayout_and_paints() {
    let dom = DomHandle::new(
        "<!doctype html><style>body{margin:0}iframe{border:0;display:block}</style><iframe width=20 height=10></iframe>",
        "https://page.test/",
    );
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], 1);
    dom.take_damage_summary();
    let iframe = dom.query_selector("iframe").unwrap() as u32;
    assert_eq!(dom.set_iframe_image(iframe, 20, 10, &red(20, 10)), 1);
    let damage: serde_json::Value =
        serde_json::from_str(&dom.take_damage_summary()).expect("damage summary json");
    let paint_ids: Vec<u32> = damage["paint"]
        .as_array()
        .expect("paint ids")
        .iter()
        .map(|id| id.as_u64().expect("node id") as u32)
        .collect();
    assert!(
        paint_ids.contains(&iframe),
        "matching-size iframe bitmap must report paint damage: {damage}"
    );
    dom.discover_pending_images();
    assert_eq!(
        dom.resolve_counts()[0],
        1,
        "matching OOPIF bitmap must not force a second full layout resolve"
    );
    let scene = dom.render_scene_raw(0, 0, 0, 0, false, false);
    let raster = crate::paint::scene_replay::SceneRasterizer::new();
    let rgba = raster.rasterize(&scene, "rgba", 80, false);
    // Top-left pixel inside the 20x10 iframe at (5, 5) must be solid red.
    let idx = (5 * 1280 + 5) * 4;
    assert_eq!(&rgba[idx..idx + 4], &[255, 0, 0, 255]);
}

#[test]
fn set_iframe_image_matching_content_box_skips_relayout() {
    let dom = DomHandle::new(
        "<!doctype html><style>body{margin:0}iframe{border:5px solid #000;display:block}</style><iframe width=20 height=10></iframe>",
        "https://page.test/",
    );
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], 1);
    let iframe = dom.query_selector("iframe").unwrap() as u32;
    assert_eq!(dom.set_iframe_image(iframe, 20, 10, &red(20, 10)), 1);
    dom.discover_pending_images();
    assert_eq!(
        dom.resolve_counts()[0],
        1,
        "content-box match on bordered iframe must not force a relayout"
    );
}

#[test]
fn set_iframe_image_mismatched_dims_still_dirties_layout() {
    let dom = DomHandle::new(
        "<!doctype html><iframe width=20 height=10></iframe>",
        "https://page.test/",
    );
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], 1);
    let iframe = dom.query_selector("iframe").unwrap() as u32;
    assert_eq!(dom.set_iframe_image(iframe, 80, 40, &red(80, 40)), 1);
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], 2);
}
