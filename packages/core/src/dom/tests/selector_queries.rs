// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Repeated selector queries reuse parsed selectors yet still see DOM changes and errors.

use crate::DomHandle;

fn page(body: &str) -> DomHandle {
    DomHandle::new(
        &format!("<!DOCTYPE html><body>{body}"),
        "https://example.com/",
    )
}

fn ids(dom: &DomHandle, selector: &str) -> Vec<String> {
    let doc = dom.doc.borrow();
    doc.query_selector_all(selector)
        .expect("query ok")
        .into_iter()
        .map(|node| {
            doc.get_node(node)
                .and_then(|n| n.attr(blitz_dom::local_name!("id")))
                .unwrap_or("")
                .into()
        })
        .collect()
}

/// Long enough that moving the last child renumbers many siblings, not just the first few.
const ROW_COUNT: usize = 70;

fn row_markup(id_prefix: &str) -> String {
    (0..ROW_COUNT)
        .map(|i| format!("<i id=\"{id_prefix}{i}\"></i>"))
        .collect()
}

/// The `child_index` of every child of `selector`, in document order.
fn child_indexes(dom: &DomHandle, selector: &str) -> Vec<Option<usize>> {
    let doc = dom.doc.borrow();
    let parent = doc
        .query_selector(selector)
        .expect("query ok")
        .expect("parent");
    let children = doc.get_node(parent).expect("parent").children();
    children
        .iter()
        .map(|id| doc.get_node(id).expect("child").child_index())
        .collect()
}

#[test]
fn repeated_query_sees_later_mutations() {
    let dom = page(r#"<ul id="u"><li id="a" class="x"></li><li id="b"></li></ul>"#);
    assert_eq!(ids(&dom, "li.x"), ["a"]);
    let b = dom.query_selector("#b").expect("query ok") as u32;
    assert!(dom.set_attribute(b, "class", "x"));
    assert_eq!(ids(&dom, "li.x"), ["a", "b"]);
}

#[test]
fn invalid_selector_fails_every_time() {
    let dom = page("<p></p>");
    let doc = dom.doc.borrow();
    assert!(doc.try_parse_selector_list("p[").is_err());
    assert!(doc.try_parse_selector_list("p[").is_err());
    assert!(doc.try_parse_selector_list("p").is_ok());
}

#[test]
fn base_url_change_keeps_queries_working() {
    let dom = page(r#"<p id="p"></p>"#);
    assert_eq!(ids(&dom, "p"), ["p"]);
    dom.doc.borrow_mut().set_base_url("https://other.example/");
    assert_eq!(ids(&dom, "p"), ["p"]);
}

#[test]
fn child_indexes_stay_exact_after_reordering() {
    let (a_items, b_items) = (row_markup("i"), row_markup("j"));
    let dom = page(&format!(
        r#"<div id="a">{a_items}</div><div id="b">{b_items}</div>"#
    ));
    let expected: Vec<Option<usize>> = (0..ROW_COUNT).map(Some).collect();
    assert_eq!(child_indexes(&dom, "#a"), expected);
    assert_eq!(child_indexes(&dom, "#b"), expected);

    let a = dom.query_selector("#a").expect("query ok") as u32;
    for _ in 0..3 {
        let last = dom.query_selector("#a > i:last-child").expect("query ok") as u32;
        let first = dom.query_selector("#a > i").expect("query ok") as u32;
        assert!(dom.insert_before_node(a, last, first));
        assert_eq!(child_indexes(&dom, "#a"), expected);
    }

    assert_eq!(ids(&dom, "#a > i:first-child"), ["i67"]);
    assert_eq!(ids(&dom, "#i67 + i"), ["i68"]);
    assert_eq!(ids(&dom, "#i66 + i"), Vec::<String>::new());
}

#[test]
fn sibling_combinators_skip_text_and_comments() {
    let dom = page(
        r#"<div><i id="a"></i> text <!-- c --> more <b id="b"></b> <!-- d --> <s id="c"></s></div>"#,
    );
    assert_eq!(ids(&dom, "#a + b"), ["b"]);
    assert_eq!(ids(&dom, "#b + s"), ["c"]);
    assert_eq!(ids(&dom, "#a ~ *"), ["b", "c"]);
    assert_eq!(ids(&dom, "b:nth-child(2)"), ["b"]);
    assert_eq!(ids(&dom, "i:nth-last-child(3)"), ["a"]);
    assert_eq!(ids(&dom, "b:nth-last-of-type(1)"), ["b"]);
    assert_eq!(ids(&dom, "i + s"), Vec::<String>::new());
    assert_eq!(ids(&dom, "s:last-child, i:first-child"), ["a", "c"]);
}

#[test]
fn bare_tag_query_selector_all_matches_stylo_across_html_svg_template_and_shadow() {
    let dom = page(
        r#"<div id="wrap"><link id="l1" rel="stylesheet"><my-el id="c1"></my-el><template id="t"></template><svg id="s"><foreignObject id="fo"><span id="in-fo"></span></foreignObject></svg><div id="host"></div></div>"#,
    );
    let tpl = dom.query_selector("#t").expect("query ok") as u32;
    let tpl_frag = dom.create_element("#document-fragment");
    let tpl_link = dom.create_element("link");
    dom.set_attribute(tpl_link, "id", "tpl");
    assert!(dom.append_child_node(tpl_frag, tpl_link));
    assert!(dom.set_template_contents(tpl, tpl_frag));
    let host = dom.query_selector("#host").expect("query ok") as u32;
    let shadow = dom.attach_shadow(host, "open");
    assert!(shadow >= 0, "attach shadow");
    let shadow = shadow as u32;
    let shadow_link = dom.create_element("link");
    dom.set_attribute(shadow_link, "id", "sl");
    assert!(dom.append_child_node(shadow, shadow_link));

    let ext_to_id = |ext_ids: Vec<i32>| -> Vec<String> {
        let doc = dom.doc.borrow();
        ext_ids
            .into_iter()
            .map(|eid| {
                let nid = dom.resolve_node_id(eid as u32).expect("valid id");
                doc.get_node(nid)
                    .and_then(|n| n.attr(blitz_dom::local_name!("id")))
                    .unwrap_or("")
                    .into()
            })
            .collect()
    };

    for sel in [
        "link",
        "LINK",
        "  div\n",
        "my-el",
        "foreignObject",
        "foreignobject",
        "span",
    ] {
        let fast = ext_to_id(dom.query_selector_all(sel).expect("fast query ok"));
        let stylo = ids(&dom, sel);
        assert_eq!(fast, stylo, "mismatch for selector {sel:?}");
    }
    assert_eq!(ext_to_id(dom.query_selector_all("link").unwrap()), ["l1"]);
    assert_eq!(
        ext_to_id(dom.query_selector_all("foreignObject").unwrap()),
        ["fo"]
    );
    assert_eq!(
        ext_to_id(dom.query_selector_all("foreignobject").unwrap()),
        Vec::<String>::new()
    );

    let wrap = dom.query_selector("#wrap").expect("query ok") as u32;
    assert_eq!(
        ext_to_id(dom.query_selector_all_in_subtree(wrap, "div").unwrap()),
        ["host"]
    );
    assert_eq!(
        ext_to_id(dom.query_selector_all_in_subtree(shadow, "link").unwrap()),
        ["sl"]
    );
    // Negative controls: compound selectors still use Stylo and match accurately.
    assert_eq!(
        ext_to_id(dom.query_selector_all("link[rel]").unwrap()),
        ["l1"]
    );
    assert_eq!(
        ext_to_id(dom.query_selector_all("div > my-el").unwrap()),
        ["c1"]
    );
}

#[test]
fn stylesheet_tree_order_preserved_when_moved_and_in_shadow_root() {
    let dom = DomHandle::new(
        r#"<!DOCTYPE html><html><head><style id="s1">#t { color: rgb(255, 0, 0); }</style><style id="s2">#t { color: rgb(0, 128, 0); }</style></head><body><p id="t">x</p><div id="host"></div></body></html>"#,
        "https://example.com/",
    );
    let color = |id: u32| dom.computed_style_value(id, "color").unwrap_or_default();
    let head = dom.query_selector("head").unwrap() as u32;
    let s1 = dom.query_selector("#s1").unwrap() as u32;
    let t = dom.query_selector("#t").unwrap() as u32;
    dom.resolve_layout();
    assert_eq!(color(t), "rgb(0, 128, 0)");

    // Move s1 after s2 so s1 has a lower NodeId but later tree position.
    assert!(dom.append_child_node(head, s1));
    dom.resolve_layout();
    assert_eq!(color(t), "rgb(255, 0, 0)");

    // Same invariant inside a shadow root (isolated from document styles).
    let host = dom.query_selector("#host").unwrap() as u32;
    let shadow = dom.attach_shadow(host, "open");
    assert!(shadow >= 0, "attach shadow");
    let shadow = shadow as u32;
    let st_a = dom.create_element("style");
    let st_a_text = dom.create_text_node("#p { color: rgb(1, 2, 3); }");
    dom.append_child_node(st_a, st_a_text);
    let st_b = dom.create_element("style");
    let st_b_text = dom.create_text_node("#p { color: rgb(4, 5, 6); }");
    dom.append_child_node(st_b, st_b_text);
    let p = dom.create_element("p");
    dom.set_attribute(p, "id", "p");
    dom.append_child_node(shadow, st_a);
    dom.append_child_node(shadow, st_b);
    dom.append_child_node(shadow, p);
    dom.resolve_layout();
    assert_eq!(color(p), "rgb(4, 5, 6)");

    assert!(dom.append_child_node(shadow, st_a));
    dom.resolve_layout();
    assert_eq!(color(p), "rgb(1, 2, 3)");
}

#[test]
fn deeply_nested_stylesheets_order_correctly_under_budget_fallback() {
    // K=120 stylesheets across depth=30 gives K*depth=3600 >> ~200 nodes so tree_position_path
    // trips its node-count budget and falls back to the linear walk without deep layout recursion.
    let depth = 30usize;
    let per_level = 4usize;
    let total = depth * per_level;
    let mut html = String::from("<!DOCTYPE html><html><head></head><body>");
    let mut idx = 0usize;
    for _ in 0..depth {
        html.push_str("<div>");
        for _ in 0..per_level {
            html.push_str(&format!(
                "<style id=\"s{idx}\">#t {{ color: rgb({}, 10, 20); }}</style>",
                idx % 250
            ));
            idx += 1;
        }
    }
    html.push_str("<p id=\"t\">x</p>");
    for _ in 0..depth {
        html.push_str("</div>");
    }
    html.push_str("</body></html>");
    let dom = DomHandle::new(&html, "https://example.com/");
    dom.resolve_layout();
    let t = dom.query_selector("#t").unwrap() as u32;
    assert_eq!(
        dom.computed_style_value(t, "color").unwrap_or_default(),
        format!("rgb({}, 10, 20)", (total - 1) % 250)
    );
    // Moving s0 to the end of body makes it last in document order even under budget fallback.
    let body = dom.query_selector("body").unwrap() as u32;
    let s0 = dom.query_selector("#s0").unwrap() as u32;
    assert!(dom.append_child_node(body, s0));
    dom.resolve_layout();
    assert_eq!(
        dom.computed_style_value(t, "color").unwrap_or_default(),
        "rgb(0, 10, 20)"
    );
}
