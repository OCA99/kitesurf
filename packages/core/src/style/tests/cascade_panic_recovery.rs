// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

#![cfg(test)]

use crate::DomHandle;

#[test]
fn should_process_descendants_tolerates_missing_primary() {
    use ::style::data::ElementData;
    use ::style::invalidation::element::state_and_attributes::should_process_descendants;

    let unstyled = ElementData::default();
    assert!(
        !should_process_descendants(&unstyled),
        "data without primary styles must be skipped, not unwrapped"
    );
}

#[test]
fn clear_style_snapshots_resets_pending_snapshots() {
    let html = r##"<!DOCTYPE html>
<html><head><style>.x { color: rgb(1, 2, 3); }</style></head>
<body><div id="a" class="x">hi</div></body></html>"##;

    let dom = DomHandle::new(html, "https://test.example/");
    dom.resolve_layout();
    let id = dom.query_selector("#a").expect("query ok");
    assert!(id >= 0, "#a found");
    let id = id as u32;

    assert!(dom.set_attribute(id, "class", "y"));
    {
        let doc = dom.doc.borrow();
        assert!(
            doc.get_node(crate::blitz_node_id(id))
                .expect("node")
                .has_snapshot(),
            "set_attribute on a styled element must mint a snapshot"
        );
    }

    {
        let mut doc = dom.doc.borrow_mut();
        doc.as_mut().clear_style_snapshots();
    }
    {
        let doc = dom.doc.borrow();
        assert!(
            !doc.get_node(crate::blitz_node_id(id))
                .expect("node")
                .has_snapshot(),
            "clear_style_snapshots must reset per-node has_snapshot flags"
        );
    }

    dom.layout_dirty.set(true);
    dom.resolve_layout();
}

#[test]
fn prepare_for_paint_preserves_clean_layout_when_unchanged() {
    let html = r##"<!DOCTYPE html>
<html><body><div id="a" style="width:100px;height:40px">hi</div></body></html>"##;

    let dom = DomHandle::new(html, "https://test.example/");
    dom.set_viewport(1280, 720);
    dom.resolve_layout();
    let before = dom.resolve_counts()[0];
    assert_eq!(before, 1);

    // Same viewport, already LayoutMode::Full, no unstyled nodes -> stays clean.
    assert_eq!(dom.prepare_for_paint(1280, 720), 0);
    dom.resolve_layout();
    assert_eq!(
        dom.resolve_counts()[0],
        before,
        "unchanged prepare_for_paint must not force a redundant layout resolve"
    );

    // Negative control 1: viewport change dirties layout.
    dom.prepare_for_paint(800, 600);
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], before + 1);

    // Negative control 2: transitioning from layoutMode off to full dirties layout.
    dom.set_layout_mode("off");
    dom.prepare_for_paint(800, 600);
    dom.resolve_layout();
    assert_eq!(dom.resolve_counts()[0], before + 2);
}

#[test]
fn set_hover_at_dirties_layout_for_ancestor_hover_rules() {
    let html = r##"<!DOCTYPE html>
<html><head><style>
body { margin: 0; }
div:hover button { margin-left: 200px; }
</style></head><body>
<div style="width:300px;height:60px"><button id="b" style="width:80px;height:40px">Click</button></div>
</body></html>"##;

    let dom = DomHandle::new(html, "https://test.example/");
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    let btn = dom.query_selector("#b").expect("button exists") as u32;
    let before_x = dom.ink_rect(btn).expect("initial button rect")[0];
    assert!(before_x < 50.0, "expected initial x < 50, got {before_x}");

    assert!(
        dom.set_hover_at(20.0, 20.0),
        "hovering text inside button under div:hover must mark restyle"
    );
    let after_x = dom.ink_rect(btn).expect("hovered button rect")[0];
    assert!(
        after_x >= 195.0,
        "expected hovered button to shift right by 200px, got {after_x}"
    );

    // Negative control: page with no :hover rules must not dirty layout on pointer move.
    let plain = DomHandle::new(
        r##"<!DOCTYPE html><html><body style="margin:0"><div style="width:100px;height:40px">x</div></body></html>"##,
        "https://test.example/",
    );
    plain.set_viewport(800, 600);
    plain.resolve_layout();
    let resolves_before = plain.resolve_counts()[0];
    assert!(!plain.set_hover_at(20.0, 20.0));
    plain.resolve_layout();
    assert_eq!(plain.resolve_counts()[0], resolves_before);
}
