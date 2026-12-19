// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Rasterize self-contained SVG image sources in a separate, script-free document.

use std::fmt::Write;
use std::sync::Arc;
use blitz_dom::DocumentConfig;
use blitz_traits::net::{NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::Affine;
use usvg::roxmltree::{Document, Node};

use crate::dom::xml_document::{nesting_bound, MAX_NESTING};
use crate::paint::canvas2d::{ResolvedImage, MAX_CANVAS_DIM};
use crate::resources::net::{decode_data_url, KitesurfNetProvider};

struct EmbeddedResources(KitesurfNetProvider);

impl NetProvider for EmbeddedResources {
    fn fetch(&self, id: usize, request: Request, handler: Box<dyn NetHandler>) {
        if request.url.scheme() == "data"
            && matches!(
                crate::resources::net::infer_resource_kind(&request),
                "Font" | "Image"
            )
        {
            self.0.fetch(id, request, handler);
        }
    }
}

fn numbers(value: &str) -> Option<Vec<f64>> {
    value
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f64>().ok().filter(|x| x.is_finite()))
        .collect()
}

fn transform(mut text: &str) -> Option<Affine> {
    let mut m = Affine::IDENTITY;
    while !text.trim().is_empty() {
        let (op, args) = text.split_once('(')?;
        let (params, rest) = args.split_once(')')?;
        m *= match (op.trim(), numbers(params)?.as_slice()) {
            ("matrix", [a, b, c, d, e, f]) => Affine::new([*a, *b, *c, *d, *e, *f]),
            ("translate", [x, y]) => Affine::translate((*x, *y)),
            ("translate", [x]) => Affine::translate((*x, 0.0)),
            ("scale", [x, y]) => Affine::scale_non_uniform(*x, *y),
            ("scale", [s]) => Affine::scale(*s),
            ("rotate", [a]) => Affine::rotate(a.to_radians()),
            ("rotate", [a, x, y]) => Affine::rotate_about(a.to_radians(), (*x, *y)),
            _ => return None,
        };
        text = rest.trim_start_matches([',', ' ']);
    }
    Some(m)
}

fn length(node: Node, name: &str) -> Option<f64> {
    node.attribute(name)?
        .trim_end_matches("px")
        .parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
}

fn overlay(out: &mut String, text: &str, node: Node, view: Affine) -> Option<()> {
    let mut m = view;
    let mut opacity = 1.0;
    let ancestors: Vec<_> = node.ancestors().filter(Node::is_element).collect();
    for ancestor in ancestors.into_iter().rev() {
        m *= transform(ancestor.attribute("transform").unwrap_or(""))?;
        opacity *= length(ancestor, "opacity").unwrap_or(1.0).clamp(0.0, 1.0);
    }
    m *= Affine::translate((
        length(node, "x").unwrap_or(0.0),
        length(node, "y").unwrap_or(0.0),
    ));
    let [a, b, c, d, e, f] = m.as_coeffs();
    let w = length(node, "width")?;
    let h = length(node, "height")?;
    write!(out, r#"<div style="position:absolute;left:0;top:0;width:{w}px;height:{h}px;overflow:hidden;opacity:{opacity};transform-origin:0 0;transform:matrix({a},{b},{c},{d},{e},{f})">"#).ok()?;
    for child in node.children() {
        out.push_str(&text[child.range()]);
    }
    out.push_str("</div>");
    Some(())
}

pub(super) fn raster(src: &str, width: u32, height: u32) -> Option<ResolvedImage> {
    if !src.starts_with("data:image/svg+xml")
        || src.len() > 4_194_304
        || width == 0
        || height == 0
        || width.max(height) > MAX_CANVAS_DIM
        || width * height > 2_097_152
    {
        return None;
    }
    let bytes = decode_data_url(src).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    if nesting_bound(text) > MAX_NESTING {
        return None;
    }
    let tree = Document::parse(text).ok()?;
    let root = tree.root_element();
    if root.tag_name().name() != "svg" {
        return None;
    }
    let mut view = Affine::IDENTITY;
    if let Some(v) = root.attribute("viewBox") {
        let [x, y, w, h]: [f64; 4] = numbers(v)?.try_into().ok()?;
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let (sx, sy) = (width as f64 / w, height as f64 / h);
        view = if root.attribute("preserveAspectRatio") == Some("none") {
            Affine::scale_non_uniform(sx, sy)
        } else {
            let s = sx.min(sy);
            Affine::translate(((width as f64 - w * s) / 2.0, (height as f64 - h * s) / 2.0))
                * Affine::scale(s)
        } * Affine::translate((-x, -y));
    }
    // Blitz paints SVG as a vector image. Its SVG parser skips foreignObject, so give the
    // XHTML fragments their own layout boxes with the same viewport and ancestor matrices.
    let mut html =
        String::from("<!doctype html><style>body{margin:0}body>svg{display:block}</style>");
    for node in root.descendants().filter(|n| n.has_tag_name("style")) {
        if node.text().is_some_and(|s| s.contains("@font-face")) {
            html.push_str(&text[node.range()]);
        }
    }
    html.push_str("<body>");
    html.push_str(&text[root.range()]);
    for node in root
        .descendants()
        .filter(|n| n.has_tag_name("foreignObject"))
    {
        if node
            .ancestors()
            .skip(1)
            .any(|n| n.has_tag_name("defs") || n.has_tag_name("foreignObject"))
        {
            continue;
        }
        overlay(&mut html, text, node, view)?;
    }
    let mut doc = crate::parse_html_document(
        &html,
        DocumentConfig {
            base_url: Some("https://image.invalid/".to_owned()),
            net_provider: Some(Arc::new(EmbeddedResources(KitesurfNetProvider::new()))),
            viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
            font_ctx: Some(crate::resources::fonts::get_or_init_font_context()),
            ..Default::default()
        },
        false,
    );
    for _ in 0..3 {
        doc.as_mut().handle_messages();
        doc.as_mut().resolve(0.0);
    }
    let pixels = super::screenshot::paint_rgba(doc.as_mut(), width, height, (0, 0), true);
    Some(ResolvedImage {
        width,
        height,
        rgba: peniko::Blob::new(Arc::new(pixels)),
    })
}
