// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Inserting a child restyles only the siblings whose structural selectors can change.

#![cfg(test)]

use crate::DomHandle;

const RED: &str = "rgb(255, 0, 0)";
const GREEN: &str = "rgb(0, 128, 0)";

fn styled(css: &str, body: &str) -> DomHandle {
    let html = format!("<!DOCTYPE html><style>{css}</style><body>{body}");
    let dom = DomHandle::new(&html, "https://example.com/");
    dom.set_viewport(800, 600);
    dom.resolve_layout();
    dom
}

fn id(dom: &DomHandle, selector: &str) -> u32 {
    let id = dom.query_selector(selector).expect("query ok");
    assert!(id > 0, "{selector} found");
    id as u32
}

fn color(dom: &DomHandle, node: u32) -> String {
    dom.computed_style_value(node, "color").expect("color")
}

fn insert_li(dom: &DomHandle, parent: u32, before: Option<u32>) -> u32 {
    let li = dom.create_element("li");
    let inserted = match before {
        Some(reference) => dom.insert_before_node(parent, li, reference),
        None => dom.append_child_node(parent, li),
    };
    assert!(inserted);
    li
}

fn classed_element(dom: &DomHandle, tag: &str, class: &str) -> u32 {
    let node = dom.create_element(tag);
    assert!(dom.set_attribute(node, "class", class));
    node
}

fn append_classed(dom: &DomHandle, parent: u32, tag: &str, class: &str) {
    let node = classed_element(dom, tag, class);
    assert!(dom.append_child_node(parent, node));
}

#[test]
fn prepend_restyles_the_old_first_child() {
    let dom = styled(
        "li { color: red } li:first-child { color: green }",
        r#"<ul id="u"><li id="a">a</li><li id="b">b</li></ul>"#,
    );
    let (u, a) = (id(&dom, "#u"), id(&dom, "#a"));
    assert_eq!(color(&dom, a), GREEN);

    let li = insert_li(&dom, u, Some(a));
    assert_eq!(color(&dom, li), GREEN);
    assert_eq!(color(&dom, a), RED);
}

#[test]
fn append_restyles_the_old_last_child() {
    let dom = styled(
        "li { color: red } li:last-child { color: green }",
        r#"<ul id="u"><li id="a">a</li><li id="b">b</li></ul>"#,
    );
    let (u, b) = (id(&dom, "#u"), id(&dom, "#b"));
    assert_eq!(color(&dom, b), GREEN);

    let li = insert_li(&dom, u, None);
    assert_eq!(color(&dom, li), GREEN);
    assert_eq!(color(&dom, b), RED);
}

#[test]
fn prepend_restyles_later_siblings_and_their_descendants() {
    let dom = styled(
        "span { color: red } li + li span, li:nth-child(3) > span { color: green }",
        r#"<ul id="u"><li id="a"><span id="sa">a</span></li><li id="b"><span id="sb">b</span></li></ul>"#,
    );
    let (u, a) = (id(&dom, "#u"), id(&dom, "#a"));
    let (sa, sb) = (id(&dom, "#sa"), id(&dom, "#sb"));
    assert_eq!(color(&dom, sa), RED);

    insert_li(&dom, u, Some(a));
    assert_eq!(
        color(&dom, sa),
        GREEN,
        "`li + li` now matches the old first child"
    );
    assert_eq!(
        color(&dom, sb),
        GREEN,
        "`:nth-child(3)` now matches the old second child"
    );
}

#[test]
fn append_restyles_every_child_for_from_end_selectors() {
    let dom = styled(
        "li { color: red } li:nth-last-child(3) { color: green }",
        r#"<ul id="u"><li id="a">a</li><li id="b">b</li></ul>"#,
    );
    let (u, a) = (id(&dom, "#u"), id(&dom, "#a"));
    assert_eq!(color(&dom, a), RED);

    insert_li(&dom, u, None);
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn first_insertion_restyles_an_empty_parent() {
    let dom = styled(
        "ul { color: red } ul:empty { color: green }",
        r#"<ul id="u"></ul>"#,
    );
    let u = id(&dom, "#u");
    assert_eq!(color(&dom, u), GREEN);

    insert_li(&dom, u, None);
    assert_eq!(color(&dom, u), RED);
}

#[test]
fn reinserted_element_inherits_from_its_new_parent() {
    let dom = styled(
        "#p { color: red } #q { color: green }",
        r#"<div id="p"><span id="s">s</span></div><div id="q"></div>"#,
    );
    let (q, s) = (id(&dom, "#q"), id(&dom, "#s"));
    assert_eq!(color(&dom, s), RED);

    assert!(dom.append_child_node(q, s));
    assert_eq!(color(&dom, s), GREEN);
}

#[test]
fn appending_a_sibling_restyles_an_earlier_has_anchor() {
    let dom = styled(
        ".a { color: red } .a:has(+ .b) { color: green }",
        r#"<div id="p"><span class="a" id="a">a</span></div>"#,
    );
    let (p, a) = (id(&dom, "#p"), id(&dom, "#a"));
    assert_eq!(color(&dom, a), RED);

    append_classed(&dom, p, "i", "b");
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn appending_a_descendant_restyles_a_has_anchor_without_sibling_selectors() {
    let dom = styled(
        ".a { color: red } .a:has(.b) { color: green }",
        r#"<div class="a" id="a"><span id="s">s</span></div>"#,
    );
    let (a, s) = (id(&dom, "#a"), id(&dom, "#s"));
    assert_eq!(color(&dom, a), RED);

    append_classed(&dom, s, "i", "b");
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn appending_a_sibling_restyles_an_earlier_has_anchor_in_a_shadow_tree() {
    let dom = styled("", r#"<div id="host"></div>"#);
    let host = id(&dom, "#host");
    let root = dom.attach_shadow(host, "open") as u32;

    let style = dom.create_element("style");
    let css = dom.create_text_node(".a { color: red } .a:has(+ .b) { color: green }");
    assert!(dom.append_child_node(style, css));
    assert!(dom.append_child_node(root, style));

    let (p, a) = (dom.create_element("div"), dom.create_element("span"));
    assert!(dom.set_attribute(a, "class", "a"));
    assert!(dom.append_child_node(p, a));
    assert!(dom.append_child_node(root, p));
    dom.resolve_layout();
    assert_eq!(color(&dom, a), RED);

    append_classed(&dom, p, "i", "b");
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn appending_a_later_sibling_restyles_an_earlier_has_tilde_anchor() {
    let dom = styled(
        ".a { color: red } .a:has(~ .b) { color: green }",
        r#"<div id="p"><span class="a" id="a">a</span></div>"#,
    );
    let (p, a) = (id(&dom, "#p"), id(&dom, "#a"));
    assert_eq!(color(&dom, a), RED);

    append_classed(&dom, p, "i", "b");
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn inserting_before_the_next_sibling_restyles_an_earlier_has_anchor() {
    let dom = styled(
        ".a { color: red } .a:has(+ .b) { color: green }",
        r#"<div id="p"><span class="a" id="a">a</span><i class="c" id="c">c</i></div>"#,
    );
    let (p, a, c) = (id(&dom, "#p"), id(&dom, "#a"), id(&dom, "#c"));
    assert_eq!(color(&dom, a), RED);

    let b = classed_element(&dom, "i", "b");
    assert!(dom.insert_before_node(p, b, c));
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn appending_a_sibling_restyles_a_descendant_of_a_has_anchor() {
    let dom = styled(
        "b { color: red } .a:has(+ .b2) b { color: green }",
        r#"<div id="p"><span class="a" id="a"><b id="b">b</b></span></div>"#,
    );
    let (p, b) = (id(&dom, "#p"), id(&dom, "#b"));
    assert_eq!(color(&dom, b), RED);

    append_classed(&dom, p, "i", "b2");
    assert_eq!(color(&dom, b), GREEN);
}

/// A `:has()` anchored on the parent with a structural argument changes when a child arrives, and
/// the inserted element carries no id, class or attribute for the invalidator to key on.
#[test]
fn inserting_a_child_restyles_a_parent_matching_a_structural_has() {
    let css = format!("#p{{color:{RED}}} #p:has(> .a:first-child){{color:{GREEN}}}");
    let dom = styled(&css, "<div id=p><i class=a></i><b>x</b></div>");
    let p = id(&dom, "#p");
    let first = id(&dom, "#p > i");
    assert_eq!(color(&dom, p), GREEN, "precondition: .a is the first child");

    let span = dom.create_element("span");
    assert!(dom.insert_before_node(p, span, first));
    dom.resolve_layout();

    assert_eq!(
        color(&dom, p),
        RED,
        "the anchor kept the style of the match it no longer has"
    );
}

#[test]
fn inserting_between_an_anchor_and_its_subject_unmatches_a_next_sibling_has() {
    let dom = styled(
        ".a { color: green } .a:has(+ .b) { color: red }",
        r#"<div id="p"><span class="a" id="a">a</span><i class="b" id="b">b</i></div>"#,
    );
    let (p, a, b) = (id(&dom, "#p"), id(&dom, "#a"), id(&dom, "#b"));
    assert_eq!(color(&dom, a), RED);

    let plain = dom.create_element("em");
    assert!(dom.insert_before_node(p, plain, b));
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn removing_between_an_anchor_and_its_subject_matches_a_next_sibling_has() {
    let dom = styled(
        ".a { color: red } .a:has(+ .b) { color: green }",
        r#"<div><span class="a" id="a">a</span><em id="e">e</em><i class="b">b</i></div>"#,
    );
    let (a, e) = (id(&dom, "#a"), id(&dom, "#e"));
    assert_eq!(color(&dom, a), RED);

    assert!(dom.remove_node(e));
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn removing_the_subject_unmatches_sibling_has_anchors() {
    let dom = styled(
        "span { color: green } .a:has(+ .b), .c:has(~ .b) { color: red }",
        r#"<div><span class="c" id="c">c</span><span class="a" id="a">a</span><i class="b" id="b">b</i></div>"#,
    );
    let (a, b, c) = (id(&dom, "#a"), id(&dom, "#b"), id(&dom, "#c"));
    assert_eq!(color(&dom, a), RED);
    assert_eq!(color(&dom, c), RED);

    assert!(dom.remove_node(b));
    assert_eq!(color(&dom, a), GREEN);
    assert_eq!(color(&dom, c), GREEN);
}

#[test]
fn removing_a_child_restyles_a_parent_matching_a_structural_has() {
    let css = format!("#p{{color:{RED}}} #p:has(> .a:first-child){{color:{GREEN}}}");
    let dom = styled(&css, "<div id=p><b id=x>x</b><i class=a></i></div>");
    let (p, x) = (id(&dom, "#p"), id(&dom, "#x"));
    assert_eq!(color(&dom, p), RED);

    assert!(dom.remove_node(x));
    assert_eq!(color(&dom, p), GREEN);
}

#[test]
fn appending_restyles_a_parent_matching_a_last_child_has() {
    let css = format!("#p{{color:{RED}}} #p:has(> .a:last-child){{color:{GREEN}}}");
    let dom = styled(&css, "<div id=p><b>x</b><i class=a></i></div>");
    let p = id(&dom, "#p");
    assert_eq!(color(&dom, p), GREEN);

    insert_li(&dom, p, None);
    assert_eq!(color(&dom, p), RED);
}

#[test]
fn prepending_restyles_a_parent_matching_an_nth_child_has() {
    let css = format!("#p{{color:{RED}}} #p:has(> .a:nth-child(3)){{color:{GREEN}}}");
    let dom = styled(&css, "<div id=p><b id=x>x</b><i class=a></i></div>");
    let (p, x) = (id(&dom, "#p"), id(&dom, "#x"));
    assert_eq!(color(&dom, p), RED);

    insert_li(&dom, p, Some(x));
    assert_eq!(color(&dom, p), GREEN);
    assert!(dom.remove_node(x));
    assert_eq!(color(&dom, p), RED);
}

#[test]
fn child_list_changes_restyle_a_grandparent_matching_an_empty_has() {
    let css = format!("#g{{color:{RED}}} #g:has(> .p:empty){{color:{GREEN}}}");
    let dom = styled(&css, "<div id=g><div class=p id=p></div></div>");
    let (g, p) = (id(&dom, "#g"), id(&dom, "#p"));
    assert_eq!(color(&dom, g), GREEN);

    let li = insert_li(&dom, p, None);
    assert_eq!(color(&dom, g), RED);
    assert!(dom.remove_node(li));
    assert_eq!(color(&dom, g), GREEN);
}

#[test]
fn moving_the_subject_away_unmatches_a_next_sibling_has() {
    let dom = styled(
        ".a { color: green } .a:has(+ .b) { color: red }",
        r#"<div><span class="a" id="a">a</span><i class="b" id="b">b</i></div><div id="q"></div>"#,
    );
    let (a, b, q) = (id(&dom, "#a"), id(&dom, "#b"), id(&dom, "#q"));
    assert_eq!(color(&dom, a), RED);

    assert!(dom.append_child_node(q, b));
    assert_eq!(color(&dom, a), GREEN);
}

#[test]
fn appending_text_to_a_child_flips_a_dir_auto_ancestor_after_layout() {
    let dom = styled("", r#"<div id=p dir=auto><span id=s></span></div>"#);
    let (p, s) = (id(&dom, "#p"), id(&dom, "#s"));
    assert_eq!(
        dom.computed_style_value(p, "direction").as_deref(),
        Some("ltr"),
        "precondition: no content yet"
    );

    let text = dom.create_text_node("\u{05d0}");
    assert!(dom.append_child_node(s, text));
    dom.resolve_layout();

    assert_eq!(
        dom.computed_style_value(p, "direction").as_deref(),
        Some("rtl"),
        "dir=auto ancestor kept the direction it computed before the text arrived"
    );
}

#[test]
fn appending_a_sibling_after_layout_updates_tree_counting_keyframes() {
    let dom = styled(
        "@keyframes k { from, to { font-size: calc(10px * sibling-count()); \
         width: calc(10px * sibling-count()); margin-left: calc(10px * sibling-count()) } } \
         #a { animation: k 100s linear paused }",
        r#"<div id=p><span id=a>a</span></div>"#,
    );
    let (p, a) = (id(&dom, "#p"), id(&dom, "#a"));
    for (property, expected) in [
        ("font-size", "10px"),
        ("width", "10px"),
        ("margin-left", "10px"),
    ] {
        assert_eq!(
            dom.computed_style_value(a, property).as_deref(),
            Some(expected),
            "precondition: {property}"
        );
    }

    let sibling = dom.create_element("span");
    assert!(dom.append_child_node(p, sibling));
    dom.resolve_layout();

    for (property, expected) in [
        ("font-size", "20px"),
        ("width", "20px"),
        ("margin-left", "20px"),
    ] {
        assert_eq!(
            dom.computed_style_value(a, property).as_deref(),
            Some(expected),
            "keyframe {property} kept the sibling-count it cached before the insert"
        );
    }
}

/// `dir=auto` takes its direction from the descendants' text, which no selector flag covers.
#[test]
fn appending_right_to_left_text_flips_a_dir_auto_element() {
    let dom = styled("", "<div id=p dir=auto></div>");
    let p = id(&dom, "#p");
    assert_eq!(
        dom.computed_style_value(p, "direction").as_deref(),
        Some("ltr"),
        "precondition: no content yet"
    );

    let text =
        dom.create_text_node("\u{05e9}\u{05dc}\u{05d5}\u{05dd} \u{05e2}\u{05d5}\u{05dc}\u{05dd}");
    assert!(dom.append_child_node(p, text));
    dom.resolve_layout();

    assert_eq!(
        dom.computed_style_value(p, "direction").as_deref(),
        Some("rtl"),
        "dir=auto kept the direction it computed before the text arrived"
    );
}
