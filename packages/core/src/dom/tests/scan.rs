// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

#![cfg(test)]

use blitz_dom::node::NodeData;
use blitz_dom::{BaseDocument, DocumentConfig, NodeId};
use blitz_html::HtmlDocument;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{BufferQueue, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;

// The scan feeds the page document, which parses with scripting on; compare against that parse.
// With scripting off, <noscript> content would come up as live elements the scan never reports.
fn parse_full(html: &str) -> HtmlDocument {
    crate::parse_html_document(
        html,
        DocumentConfig {
            base_url: Some("https://example.com/".to_string()),
            ..Default::default()
        },
        true,
    )
}

fn scan_value(html: &str) -> Value {
    let mut scanner = crate::dom::scan::DocScanner::new();
    scanner.push(html.as_bytes());
    serde_json::from_str(&scanner.finish()).expect("scan JSON parses")
}

fn scan_in_chunks(html: &str, chunk_bytes: usize) -> Value {
    serde_json::to_value(crate::dom::scan::scan_document_in_chunks(html, chunk_bytes))
        .expect("scan serializes")
}

#[test]
fn scan_is_the_same_whatever_the_input_chunking() {
    let html = "<!DOCTYPE html>\r\n<html><head><title>Tést &amp;\r\n café 😀</title>\
        <base href=\"/b/\"><meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'self'\">\
        <script type=\"importmap\">{\"imports\":{\"a\":\"./é.js\"}}</script></head><body>\
        <!-- c --><script src=\"x.js\" nonce=\"n\"></script><script>let s = '</scr' + 'ipt>é';\0\
        </script><svg><script>1</script></svg><textarea><script>no</script></textarea>\
        <iframe src=\"f.html\" srcdoc=\"&lt;p&gt;\"></iframe><p>&notin;&#x1F600;&#128512;</p></body></html>";
    let whole = scan_in_chunks(html, html.len());

    assert_eq!(
        whole,
        scan_value(html),
        "the exported scan reads the same document"
    );
    assert!(
        whole["scripts"].as_array().is_some_and(|s| s.len() >= 2),
        "{whole}"
    );

    for chunk_bytes in [1, 2, 3, 5, 7, 64] {
        assert_eq!(
            scan_in_chunks(html, chunk_bytes),
            whole,
            "chunks of {chunk_bytes} bytes"
        );
    }
}

// The XHTML sniff settles only at the root tag, after the leading comment; until then the scan
// holds the input back, since XHTML closes `<script/>` where HTML would read on as script text.
#[test]
fn xhtml_scan_is_the_same_whatever_the_input_chunking() {
    let html = "<!-- lead é -->\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head>\
        <title>X</title><script src=\"a.js\"/><script src=\"b.js\"></script></head><body/></html>";
    let whole = scan_value(html);

    assert_eq!(
        whole["scripts"].as_array().map(Vec::len),
        Some(2),
        "{whole}"
    );

    for chunk_bytes in [1, 2, 3, 5, 7, 64, html.len()] {
        assert_eq!(
            scan_in_chunks(html, chunk_bytes),
            whole,
            "chunks of {chunk_bytes} bytes"
        );
    }
}

fn element_local(doc: &BaseDocument, id: NodeId) -> Option<&str> {
    match &doc.get_node(id)?.data {
        NodeData::Element(d) => Some(&*d.name.local),
        _ => None,
    }
}

fn element_is_html_ns(doc: &BaseDocument, id: NodeId) -> bool {
    match &doc.get_node(id).map(|n| &n.data) {
        Some(NodeData::Element(d)) => &**d.namespace() == "http://www.w3.org/1999/xhtml",
        _ => false,
    }
}

fn has_ancestor_in(doc: &BaseDocument, id: NodeId, names: &[&str]) -> bool {
    let mut cur = doc.get_node(id).and_then(|n| n.parent_id());
    while let Some(pid) = cur {
        if let Some(local) = element_local(doc, pid) {
            if names.contains(&local) {
                return true;
            }
        }
        cur = doc.get_node(pid).and_then(|n| n.parent_id());
    }
    false
}

fn attrs_of(doc: &BaseDocument, id: NodeId) -> Vec<(String, String)> {
    match &doc.get_node(id).map(|n| &n.data) {
        Some(NodeData::Element(d)) => d
            .attrs
            .iter()
            .map(|a| (str::to_ascii_lowercase(&a.name.local), a.value.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn ground_truth(html: &str) -> Value {
    let document = parse_full(html);
    let doc: &BaseDocument = &document;
    let sel = |s: &str| -> Vec<NodeId> {
        doc.query_selector_all(s)
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default()
    };
    let script_ids = sel("script");
    let iframe_ids = sel("iframe");
    let link_ids = sel("link");
    let title_ids = sel("title");
    let base_ids = sel("base");
    let meta_ids = sel("meta");

    let hidden = ["template", "noscript"];

    let mut scripts = Vec::new();
    let mut import_maps = Vec::new();
    let visible_scripts: Vec<NodeId> = script_ids
        .iter()
        .filter_map(|&id| (!has_ancestor_in(doc, id, &hidden)).then_some(id))
        .collect();
    for (i, &id) in visible_scripts.iter().enumerate() {
        let attrs = attrs_of(doc, id);
        let raw_type = attr(&attrs, "type")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if raw_type == "importmap" {
            let body = doc
                .get_node(id)
                .map(|n| n.text_content())
                .unwrap_or_default();
            if attr(&attrs, "src").is_none() && !body.trim().is_empty() {
                import_maps.push(json!({
                    "body": body,
                    "scriptDomIndex": i,
                    "baseHref": base_ids
                        .iter()
                        .copied()
                        .filter(|&base_id| base_id < id)
                        .find_map(|base_id| {
                            attr(&attrs_of(doc, base_id), "href").map(str::to_string)
                        }),
                    "nonce": attr(&attrs, "nonce").filter(|v| !v.is_empty()),
                }));
            }
            continue;
        }
        if !raw_type.is_empty()
            && raw_type != "text/javascript"
            && raw_type != "application/javascript"
            && raw_type != "module"
        {
            continue;
        }
        let src = attr(&attrs, "src").map(str::trim).unwrap_or("");
        let body = if src.is_empty() {
            doc.get_node(id)
                .map(|n| n.text_content())
                .unwrap_or_default()
        } else {
            String::new()
        };
        if src.is_empty() && body.trim().is_empty() {
            continue;
        }
        scripts.push(json!({
            "src": if src.is_empty() { Value::Null } else { src.into() },
            "kind": if raw_type == "module" { "module" } else { "classic" },
            "defer": attr(&attrs, "defer").is_some(),
            "async": attr(&attrs, "async").is_some(),
            "body": body,
            "crossOrigin": attr(&attrs, "crossorigin"),
            "integrity": attr(&attrs, "integrity")
                .map(str::trim)
                .filter(|v| !v.is_empty()),
            "nonce": attr(&attrs, "nonce").filter(|v| !v.is_empty()),
            "scriptDomIndex": i,
        }));
    }

    let mut iframes = Vec::new();
    for &id in iframe_ids.iter() {
        if !element_is_html_ns(doc, id) || has_ancestor_in(doc, id, &["template", "noscript"]) {
            continue;
        }
        let attrs = attrs_of(doc, id);
        iframes.push(json!({
            "src": attr(&attrs, "src"),
            "srcdoc": attr(&attrs, "srcdoc"),
            "sandbox": attr(&attrs, "sandbox"),
            "name": attr(&attrs, "name"),
            "id": attr(&attrs, "id"),
            "loading": attr(&attrs, "loading"),
            "docOrderIndex": iframes.len(),
        }));
    }

    let mut module_preloads = Vec::new();
    for &id in link_ids.iter() {
        if !element_is_html_ns(doc, id) || has_ancestor_in(doc, id, &hidden) {
            continue;
        }
        let attrs = attrs_of(doc, id);
        let is_modulepreload = attr(&attrs, "rel")
            .unwrap_or("")
            .split_ascii_whitespace()
            .any(|rel| rel.eq_ignore_ascii_case("modulepreload"));
        let script_destination = attr(&attrs, "as")
            .map(|value| value.is_empty() || value.eq_ignore_ascii_case("script"))
            .unwrap_or(true);
        if let Some(href) = attr(&attrs, "href").filter(|href| !href.is_empty()) {
            if is_modulepreload && script_destination {
                module_preloads.push(json!({
                    "href": href,
                    "nonce": attr(&attrs, "nonce"),
                    "integrity": attr(&attrs, "integrity"),
                    "crossOrigin": attr(&attrs, "crossorigin"),
                }));
            }
        }
    }

    let title = title_ids
        .iter()
        .copied()
        .find(|&id| element_is_html_ns(doc, id) && !has_ancestor_in(doc, id, &hidden))
        .map(|id| {
            doc.get_node(id)
                .map(|n| n.text_content())
                .unwrap_or_default()
        })
        .unwrap_or_default();

    let base_href = base_ids
        .iter()
        .copied()
        .filter(|&id| !has_ancestor_in(doc, id, &hidden))
        .find_map(|id| attr(&attrs_of(doc, id), "href").map(|v| v.to_string()));

    let meta_csp: Vec<String> = meta_ids
        .iter()
        .copied()
        .filter(|&id| !has_ancestor_in(doc, id, &hidden))
        .filter_map(|id| {
            let attrs = attrs_of(doc, id);
            let equiv = attr(&attrs, "http-equiv")
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            (equiv == "content-security-policy")
                .then(|| {
                    attr(&attrs, "content")
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                })
                .flatten()
                .map(|v| v.to_string())
        })
        .collect();

    json!({
        "title": title,
        "baseHref": base_href,
        "metaCsp": meta_csp,
        "importMaps": import_maps,
        "scripts": scripts,
        "iframes": iframes,
        "modulePreloads": module_preloads,
    })
}

fn check(html: &str) {
    let mut scan = scan_value(html);
    if let Some(obj) = scan.as_object_mut() {
        obj.remove("source");
    }
    let truth = ground_truth(html);
    assert_eq!(
        scan, truth,
        "scan vs full-parse mismatch for:\n{html}\nscan: {scan}\ntruth: {truth}"
    );
}

fn fixture_bodies() -> Vec<String> {
    let root = crate::test_assets::engine_dir().join("test/fixtures-worker/assets");
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("fixture assets readable ({}): {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("fixture asset entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "html") {
                out.push(std::fs::read_to_string(&path).expect("fixture asset readable"));
            }
        }
    }
    out
}

#[test]
fn differential_against_fixture_worker_documents() {
    let bodies = fixture_bodies();
    assert!(
        bodies.len() >= 60,
        "expected >= 60 fixture documents on disk, got {}",
        bodies.len()
    );
    for html in &bodies {
        check(html);
    }
}

#[test]
fn script_containing_markup_lookalikes() {
    check(r#"<script>var a = "</div>"; if (x<!--y) { z(); } //--></script><div>after</div>"#);
    check("<script><!-- document.write('<script>inner<\\/script>'); --></script><script>tail()</script>");
}

#[test]
fn script_type_filtering_and_index_consumption() {
    let html = concat!(
        "<script type=text/plain>data blob</script>",
        "<script type='application/ld+json'>{\"a\":1}</script>",
        "<script>real()</script>",
        "<script type=module src=/m.js></script>",
    );
    check(html);
    let v = scan_value(html);
    assert_eq!(v["scripts"][0]["scriptDomIndex"], 2);
    assert_eq!(v["scripts"][1]["scriptDomIndex"], 3);
    assert_eq!(v["scripts"][1]["kind"], "module");
}

#[test]
fn import_maps_are_captured_in_document_order() {
    let html = concat!(
        r#"<script type="importmap">{"imports":{"one":"/one.js"}}</script>"#,
        "<script type=module>import 'one'</script>",
        r#"<script type="importmap" nonce="r4nd0m">{"imports":{"two":"/two.js"}}</script>"#,
    );
    check(html);
    let v = scan_value(html);
    assert_eq!(v["importMaps"].as_array().unwrap().len(), 2);
    assert!(v["importMaps"][0]["body"].as_str().unwrap().contains("one"));
    assert_eq!(v["importMaps"][0]["nonce"], Value::Null);
    assert_eq!(v["importMaps"][1]["nonce"], "r4nd0m");
    assert_eq!(v["importMaps"][1]["scriptDomIndex"], 2);
    assert_eq!(v["scripts"][0]["scriptDomIndex"], 1);
}

#[test]
fn attributes_with_weird_quoting() {
    check(concat!(
        "<script src = ok.js defer async=async crossorigin=''></script>",
        "<script SRC=\"upper.js\" CrossOrigin=use-credentials></script>",
        "<iframe src='a.html' name=frame1></iframe>",
    ));
}

#[test]
fn uppercase_tags() {
    check(concat!(
        "<HTML><HEAD><TITLE>Shouty</TITLE><BASE HREF='/sub/'></HEAD>",
        "<BODY><SCRIPT>UP()</SCRIPT><IFRAME SRC=F.HTML></IFRAME></BODY></HTML>",
    ));
}

#[test]
fn title_with_entities_and_base_relative() {
    check("<title>a &amp; b &lt;c&gt;</title><base href=sub/dir/><script>x()</script>");
    check("<base target=_blank><base href=/late/><title>one</title><title>two</title>");
}

#[test]
fn unclosed_script_swallows_rest_of_document() {
    check("<div>before</div><script>tail = '<div>not a div</div>'");
    check("<title>never closed");
}

#[test]
fn iframe_sandbox_and_srcdoc_are_captured() {
    check(concat!(
        "<iframe src=a.html sandbox></iframe>",
        r#"<iframe srcdoc="<p>x</p>" sandbox="allow-scripts"></iframe>"#,
        "<iframe src=b.html sandbox=\"  ALLOW-FORMS  \"></iframe>",
    ));
    // An absent attribute and an empty one must stay distinguishable; the raw value is preserved.
    let v = scan_value("<iframe src=a.html></iframe><iframe src=b.html sandbox></iframe>");
    assert_eq!(v["iframes"][0]["sandbox"], Value::Null);
    assert_eq!(v["iframes"][1]["sandbox"], "");
}

#[test]
fn iframe_inside_select_and_tables() {
    // html5ever (since 0.39) follows the modern spec: no InSelect insertion
    // mode, so the iframe is a real element on both paths.
    check("<select><iframe src=inner.html name=n1></iframe></select>");
    check("<table><script>inTable()</script><tr><td><iframe src=cell.html></iframe></table>");
}

#[test]
fn svg_foreign_content_scripts() {
    check(concat!(
        "<svg><script>svgScript(1 < 2)</script></svg>",
        "<script>htmlAfterSvg()</script>",
    ));
    check("<svg><script><![CDATA[if (a < b && c > d) run();]]></script></svg>");
    check("<svg><svg><script>nested()</script></svg></svg><script>after()</script>");
}

#[test]
fn nested_template_scripts_are_skipped() {
    let html = concat!(
        "<template><script>t1()</script>",
        "<template><script>t2()</script></template></template>",
        "<script>live()</script>",
        "<template><iframe src=t.html></iframe></template>",
    );
    check(html);
    let document = parse_full(html);
    assert_eq!(document.query_selector_all("script").unwrap().len(), 3);
    let v = scan_value(html);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(v["scripts"][0]["body"], "live()");
    assert_eq!(v["scripts"][0]["scriptDomIndex"], 0);
    assert_eq!(v["iframes"].as_array().unwrap().len(), 0);
}

#[test]
fn noscript_content_is_inert() {
    let html = concat!(
        "<body><noscript><script>never()</script>",
        "<iframe src=fallback.html></iframe></noscript>",
        "<script>runs()</script></body>",
    );
    check(html);
    let document = parse_full(html);
    assert_eq!(document.query_selector_all("script").unwrap().len(), 1);
    assert_eq!(document.query_selector_all("iframe").unwrap().len(), 0);
    let v = scan_value(html);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(v["scripts"][0]["body"], "runs()");
    assert_eq!(v["scripts"][0]["scriptDomIndex"], 0);
    assert_eq!(v["iframes"].as_array().unwrap().len(), 0);
}

#[test]
fn noscript_in_head_stays_raw_text() {
    let html = "<head><noscript><script>never()</script></noscript></head>";
    check(html);
    let v = scan_value(html);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 0);
    let document = parse_full(html);
    assert_eq!(document.query_selector_all("script").unwrap().len(), 0);
    let in_head = document.query_selector_all("head > noscript").unwrap();
    assert_eq!(in_head.len(), 1);
}

#[test]
fn blank_and_srcd_script_bodies() {
    let html = concat!(
        "<script>   \n\t  </script>",
        "<script src=/a.js>ignored inline text</script>",
    );
    check(html);
    let v = scan_value(html);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(v["scripts"][0]["scriptDomIndex"], 1);
    assert_eq!(v["scripts"][0]["body"], "");
}

#[test]
fn xhtml_cdata_script_body_matches_the_xml_parse() {
    let html = concat!(
        "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" ",
        "\"http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd\">\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body><script type=\"text/javascript\"><![CDATA[\n",
        "  var x = 1 < 2;\n",
        "]]></script></body></html>",
    );
    check(html);
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert!(!body.contains("CDATA"), "markers survived: {body:?}");
    assert!(body.contains("var x = 1 < 2;"), "code lost: {body:?}");
}

#[test]
fn xml_prolog_document_also_strips_cdata() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body><script><![CDATA[ var a = 1 < 2; ]]></script>",
        "</body></html>",
    );
    check(html);
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert!(!body.contains("CDATA"), "markers survived: {body:?}");
    assert!(body.contains("var a = 1 < 2;"), "code lost: {body:?}");
}

#[test]
fn xhtml_multi_and_empty_cdata_sections() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body>",
        "<script><![CDATA[var a = 1;]]> <![CDATA[var b = 2;]]></script>",
        "<script><![CDATA[]]></script>",
        "</body></html>",
    );
    check(html);
    let v = scan_value(html);
    let scripts = v["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 1, "empty-section script must drop out");
    let body = scripts[0]["body"].as_str().unwrap();
    assert!(body.contains("var a = 1;"), "first section lost: {body:?}");
    assert!(body.contains("var b = 2;"), "second section lost: {body:?}");
}

#[test]
fn html_document_keeps_cdata_markers_verbatim() {
    let html = concat!(
        "<!DOCTYPE html><html><head><title>t</title></head><body>",
        "<script><![CDATA[ var y = 1; ]]></script></body></html>",
    );
    check(html);
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert!(body.contains("<![CDATA["), "markers stripped: {body:?}");
}

#[test]
fn html_doctype_with_xhtml_later_on_its_line_parses_as_html() {
    let html = concat!(
        "<!DOCTYPE html><html><head><link rel=\"preconnect\" href=\"https://a/\">",
        "<link rel=\"preconnect\" href=\"https://b/\"><title>T</title>",
        "<script>var x = ct === \"application/xhtml+xml\";</script>",
        "</head><body><p>x</p></body></html>",
    );
    check(html);
    let document = parse_full(html);
    let doc: &BaseDocument = &document;
    let title = doc.query_selector_all("title").unwrap()[0];
    let parent = doc.get_node(title).and_then(|n| n.parent_id()).unwrap();
    assert_eq!(
        element_local(doc, parent),
        Some("head"),
        "title nested under a void element"
    );
    assert!(element_is_html_ns(doc, title), "parsed as XML, not HTML");
}

#[test]
fn internal_subset_doctype_with_xhtml_root_stays_xml() {
    let html = concat!(
        "<!DOCTYPE html [<!--x-->]><html xmlns=\"http://www.w3.org/1999/xhtml\">\n",
        "<head><title>t</title><script src=\"/a.js\" /><script>b();</script></head></html>",
    );
    check(html);
    let scripts = scan_value(html)["scripts"].as_array().unwrap().len();
    assert_eq!(
        scripts, 2,
        "self-closing script swallowed its sibling: parsed as HTML"
    );
}

#[test]
fn xhtml_doctype_after_prolog_misc_stays_xml() {
    let doctype = concat!(
        "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Strict//EN\" ",
        "\"http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd\">\n",
    );
    let body = "<html><head><script src=\"/a.js\" /><script>b();</script></head></html>";

    for prolog_misc in [
        "<!-- comment before doctype -->\n",
        "<?xml-stylesheet href=\"theme.css\"?>\n",
    ] {
        let html = format!("{prolog_misc}{doctype}{body}");
        check(&html);
        let scripts = scan_value(&html)["scripts"].as_array().unwrap().len();
        assert_eq!(
            scripts, 2,
            "XHTML doctype after prolog misc was ignored: {html}"
        );
    }
}

#[test]
fn start_tag_text_inside_prolog_markup_keeps_the_xhtml_root() {
    for prolog in [
        "<!DOCTYPE html><!-- <svg> --><html ",
        "<!DOCTYPE html [<!ENTITY e \"<b>\">]><html ",
        "<!DOCTYPE html><html data-x=\"<b>\" ",
    ] {
        let html = format!(
            "{prolog}xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>\
             <script src=\"/a.js\" /><script>b();</script></head></html>"
        );
        check(&html);
        let scripts = scan_value(&html)["scripts"].as_array().unwrap().len();
        assert_eq!(scripts, 2, "parsed as HTML: {html}");
    }
}

#[test]
fn html_doctype_sniff_ignores_xhtml_outside_the_doctype_and_root_namespace() {
    for html in [
        "<!DOCTYPE html><!-- XHTML --><html><head><script src=\"/a.js\" /><script>b();</script></head></html>",
        "<!DOCTYPE html><htmlish xmlns=\"http://www.w3.org/1999/xhtml\"><head><script src=\"/a.js\" /><script>b();</script></head></htmlish>",
        "<!DOCTYPE html><html data-note=\"xhtml\"><head><script src=\"/a.js\" /><script>b();</script></head></html>",
        "<!DOCTYPE html><html>text says xhtml<head><script src=\"/a.js\" /><script>b();</script></head></html>",
        "<htmlish xmlns=\"http://www.w3.org/1999/xhtml\"><head><script src=\"/a.js\" /><script>b();</script></head></htmlish>",
        "<!DOCTYPE html><html\u{000c}xmlns=\"http://www.w3.org/1999/xhtml\"><head><script src=\"/a.js\" /><script>b();</script></head></html>",
        "<!DOCTYPE html>\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><script src=\"/a.js\" /><script>b();</script></head></html>",
    ] {
        check(html);
        let scripts = scan_value(html)["scripts"].as_array().unwrap().len();
        assert_eq!(scripts, 1, "misrouted as XML: {html}");
    }
}

#[test]
fn xml_stylesheet_processing_instruction_is_not_an_xml_declaration() {
    let html = concat!(
        "<?xml-stylesheet href=\"theme.css\"?><html><head>",
        "<script src=\"/a.js\" /><script>b();</script></head></html>",
    );
    check(html);
    assert_eq!(scan_value(html)["scripts"].as_array().unwrap().len(), 1);
}

#[test]
fn xhtml_self_closing_script_does_not_swallow_siblings() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "<script src=\"/resources/testharness.js\" type=\"text/javascript\" />",
        "<script src=\"/resources/testharnessreport.js\" type=\"text/javascript\" />",
        "<style type=\"text/css\"><![CDATA[ div { color: red } ]]></style>",
        "</head><body><script>run();</script></body></html>",
    );
    check(html);
    let v = scan_value(html);
    let scripts = v["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 3, "sibling scripts lost: {scripts:?}");
    assert_eq!(scripts[1]["src"], "/resources/testharnessreport.js");
    assert_eq!(scripts[2]["body"], "run();");
}

#[test]
fn xhtml_self_closing_iframe_does_not_swallow_siblings() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body>",
        "<iframe id=\"subset1\" src=\"iframe1.xml\" />",
        "<iframe id=\"subset2\" src=\"iframe2.xml\" />",
        "</body></html>",
    );
    check(html);
    let v = scan_value(html);
    let iframes = v["iframes"].as_array().unwrap();
    assert_eq!(iframes.len(), 2, "second iframe swallowed: {iframes:?}");
    assert_eq!(iframes[1]["src"], "iframe2.xml");
}

#[test]
fn iframe_loading_attribute_is_scanned() {
    let html = concat!(
        "<html><body>",
        "<iframe src=\"a.html\"></iframe>",
        "<iframe src=\"b.html\" loading=\"lazy\"></iframe>",
        "<iframe src=\"c.html\" LOADING=\"LAZY\"></iframe>",
        "<iframe src=\"d.html\" loading=\"eager\"></iframe>",
        "</body></html>",
    );
    check(html);
    let v = scan_value(html);
    let iframes = v["iframes"].as_array().unwrap();
    assert_eq!(iframes.len(), 4);
    assert!(iframes[0]["loading"].is_null());
    assert_eq!(iframes[1]["loading"], "lazy");
    assert_eq!(iframes[2]["loading"], "LAZY");
    assert_eq!(iframes[3]["loading"], "eager");
}

#[test]
fn iframe_name_and_id_are_scanned() {
    let html = concat!(
        "<html><body>",
        "<iframe src=\"a.html\" name=\"named\" id=\"first\"></iframe>",
        "<iframe src=\"b.html\" id=\"second\"></iframe>",
        "<iframe src=\"c.html\"></iframe>",
        "</body></html>",
    );
    check(html);
    let v = scan_value(html);
    let iframes = v["iframes"].as_array().unwrap();
    assert_eq!(iframes.len(), 3);
    assert_eq!(iframes[0]["name"], "named");
    assert_eq!(iframes[0]["id"], "first");
    assert!(iframes[1]["name"].is_null());
    assert_eq!(iframes[1]["id"], "second");
    assert!(iframes[2]["id"].is_null());
}

#[test]
fn xhtml_script_body_expands_char_refs() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body><script>if (a &lt; b &amp;&amp; c &gt; d) run(&apos;x&#41;&apos;);",
        "</script></body></html>",
    );
    check(html);
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert_eq!(body, "if (a < b && c > d) run('x)');");
}

#[test]
fn source_scan_outline_and_font_signals_match_contract() {
    // Real canvas enables full outlines (including non-Latin).
    let canvas = scan_value("<canvas width=100></canvas><p>漢字 한글 →</p>")["source"].clone();
    assert_eq!(canvas["fonts"]["outline"], true);
    assert_eq!(canvas["fonts"]["outlineNonLatin"], true);
    assert_eq!(canvas["fonts"]["cjk"], true);
    assert_eq!(canvas["fonts"]["symbols"], true);
    assert_eq!(canvas["fonts"]["scripts"], json!(["Hang"]));

    // Canvas in attribute, comment, or script does not enable outlines.
    for fake in [
        r#"<div data-tag="<canvas></canvas>"><p>漢字</p></div>"#,
        "<!-- <canvas></canvas> --><p>漢字</p>",
        r#"<script>const s = "<canvas></canvas>";</script><p>漢字</p>"#,
        r#"<div title="</x><canvas>">t</div>"#,
    ] {
        let f = &scan_value(fake)["source"]["fonts"];
        assert_eq!(f["outline"], false, "fake canvas: {fake}");
        assert_eq!(f["outlineNonLatin"], false, "fake canvas: {fake}");
    }

    // Latin-only SVG text keeps non-Latin faces lazy; non-Latin SVG text (including named
    // entities decoded by html5ever) upgrades to full outlines.
    let latin_svg = scan_value("<svg><text>Hello &mdash; café</text></svg><p>漢字</p>");
    assert_eq!(latin_svg["source"]["fonts"]["outline"], true);
    assert_eq!(latin_svg["source"]["fonts"]["outlineNonLatin"], false);
    assert_eq!(latin_svg["source"]["fonts"]["cjk"], true);

    for non_latin_svg in [
        "<svg><text>漢</text></svg>",
        "<svg><text>&#x6F22;</text></svg>",
        "<svg><text>&infin;</text></svg>",
        "<svg width=100%/><text>漢</text></svg>",
        r#"<svg data-x="a/>b"><text>漢</text></svg>"#,
        r#"<svg><rect data-x="</svg>"/><text>漢</text></svg>"#,
        "<svg><!-- </svg> --><text>漢</text></svg>",
        "<svg><!-- </svg> --!><text>漢</text></svg>",
        "<svg><![CDATA[</svg>]]><text>漢</text></svg>",
        "<svg><foreignObject><textarea></svg></textarea></foreignObject><text>漢</text></svg>",
        "<svg><foreignObject><style>/* </svg> */</style></foreignObject><text>漢</text></svg>",
        "<svg><foreignObject><title></svg></title><p>hi</p></foreignObject><text>漢</text></svg>",
        "<svg><foreignObject><span></svg></span></foreignObject><text>漢</text></svg>",
        "<svg><foreignObject><svg><p>x</p></foreignObject><text>漢</text></svg>",
        "<svg><desc><textarea></svg></textarea></desc><text>漢</text></svg>",
        "<head><title>d</title></head><svg><title><title></svg></title><p>x</p></title><text>漢</text></svg>",
        r#"<iframe srcdoc="<svg><text>Hello</text></svg>"></iframe>"#,
        r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><script src="a.js"/><canvas></canvas></html>"#,
    ] {
        let f = &scan_value(non_latin_svg)["source"]["fonts"];
        assert_eq!(f["outline"], true, "{non_latin_svg}");
        assert_eq!(f["outlineNonLatin"], true, "{non_latin_svg}");
    }

    // Icon-only SVG followed by HTML <text> does not request outlines.
    let icon_only = scan_value("<svg><rect/></svg><text>outside</text>");
    assert_eq!(icon_only["source"]["fonts"]["outline"], false);
    assert_eq!(icon_only["source"]["fonts"]["outlineNonLatin"], false);
}

#[test]
fn source_scan_outline_fixtures_match_js_contract() {
    // Real <canvas> enables full outlines (including non-Latin).
    let canvas =
        scan_value("<canvas width=100 height=100></canvas><p>漢字 한글 →</p>")["source"].clone();
    assert_eq!(canvas["fonts"]["outline"], true);
    assert_eq!(canvas["fonts"]["outlineNonLatin"], true);
    assert_eq!(canvas["fonts"]["cjk"], true);
    assert_eq!(canvas["fonts"]["scripts"], json!(["Hang"]));

    // <canvas> mentions in quoted attributes, comments, and scripts are not elements.
    let attr = scan_value(
        r#"<a title="Use the HTML <img> or <canvas> element">canvas</a><p>漢字 한글 →</p>"#,
    )["source"]["fonts"]
        .clone();
    assert_eq!(attr["outline"], false);
    assert_eq!(attr["outlineNonLatin"], false);
    assert_eq!(attr["cjk"], true);
    for html in [
        "<!-- <canvas></canvas> --><p>漢字</p>",
        r#"<script>const s = "<canvas></canvas>";</script><p>漢字</p>"#,
    ] {
        let f = &scan_value(html)["source"]["fonts"];
        assert_eq!(f["outline"], false, "{html}");
        assert_eq!(f["outlineNonLatin"], false, "{html}");
    }

    // Repeated unclosed <svg> tokens and large Latin SVG pages stay lazy for non-Latin.
    let unclosed = format!("<text>{}>", "<svg ".repeat(40_000));
    let f = &scan_value(&unclosed)["source"]["fonts"];
    assert_eq!(f["outline"], false);
    assert_eq!(f["outlineNonLatin"], false);

    let many_svgs = format!(
        "<p>&amp;</p>{}",
        "<svg><text>hello</text></svg>".repeat(120_000)
    );
    let f = &scan_value(&many_svgs)["source"]["fonts"];
    assert_eq!(f["outline"], true);
    assert_eq!(f["outlineNonLatin"], false);

    // Static <svg><text> with Latin-only text keeps non-Latin faces lazy.
    let latin_svg = concat!(
        "<p>漢字 한글 العربية ∑</p>",
        r#"<svg viewBox="0 0 100 20"><text x="0" y="15">Hello 10"#,
        "\u{2009}",
        "px — €5</text></svg>",
        r##"<svg viewBox="0 0 100 20"><foreignObject><a href="#x">fetch graph</a></foreignObject></svg>"##,
    );
    let f = &scan_value(latin_svg)["source"]["fonts"];
    assert_eq!(f["outline"], true);
    assert_eq!(f["outlineNonLatin"], false);
    assert_eq!(f["cjk"], true);
}

#[test]
fn source_scan_non_latin_svg_fixtures() {
    for (label, html) in [
        ("CJK in SVG", "<svg><text>漢字</text></svg>"),
        (
            "CJK punctuation in SVG",
            "<svg><text>「テスト」</text></svg>",
        ),
        (
            "Katakana extension in SVG",
            "<svg><text>\u{31F0}</text></svg>",
        ),
        ("Hangul in SVG", "<svg><text>한글</text></svg>"),
        ("symbol in SVG", "<svg><text>→</text></svg>"),
        (
            "numeric char ref in SVG",
            "<svg><text>&#x6F22;</text></svg>",
        ),
        (
            "uncommon named ref in SVG",
            "<svg><text>&rarr;</text></svg>",
        ),
        (
            "quoted /> in svg open tag",
            r#"<svg data-x="a/>b"><text>漢</text></svg>"#,
        ),
        (
            "unquoted / in svg attr",
            "<svg width=100%/><text>漢</text></svg>",
        ),
        (
            "quoted </svg> inside svg",
            r#"<svg><rect data-x="</svg>"/><text>漢</text></svg>"#,
        ),
        (
            "commented </svg>",
            "<svg><!-- </svg> --><text>漢</text></svg>",
        ),
        (
            "bang-commented </svg>",
            "<svg><!-- </svg> --!><text>漢</text></svg>",
        ),
        (
            "bogus-comment </svg>",
            "<svg><! </svg> --><text>漢</text></svg>",
        ),
        (
            "processing-instruction </svg>",
            "<svg><?pi </svg> ?><text>漢</text></svg>",
        ),
        (
            "slash-space in svg open tag",
            "<svg/ ><text>漢</text></svg>",
        ),
        (
            "CDATA </svg>",
            "<svg><![CDATA[</svg>]]><text>漢</text></svg>",
        ),
        (
            "unquoted quote before canvas",
            r#"<div data=a"b><canvas></canvas></div>"#,
        ),
        (
            "<foreignObject>",
            "<svg><foreignObject><textarea></svg></textarea></foreignObject><text>漢</text></svg>",
        ),
        (
            "<iframe srcdoc>",
            r#"<iframe srcdoc="<svg><text>Hello</text></svg>"></iframe>"#,
        ),
        (
            "self-closing XHTML script before canvas",
            r#"<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><script src="a.js"/><canvas></canvas></html>"#,
        ),
    ] {
        let f = &scan_value(html)["source"]["fonts"];
        assert_eq!(f["outline"], true, "{label}: {html}");
        assert_eq!(f["outlineNonLatin"], true, "{label}: {html}");
    }
}

#[test]
fn source_scan_outline_negative_fixtures() {
    for (label, html) in [
        (
            "<text> outside <svg>",
            "<svg><rect/></svg><text>outside</text>",
        ),
        (
            "quoted </x><canvas>",
            r#"<div title="</x><canvas>">t</div>"#,
        ),
        (
            "escaped <iframe srcdoc>",
            "<pre>&lt;iframe srcdoc=&quot;&lt;svg&gt;&lt;/svg&gt;&quot;&gt;</pre><p>漢字</p>",
        ),
        (
            "data-srcdoc attribute on iframe",
            r#"<iframe data-srcdoc="x"></iframe><p>漢</p>"#,
        ),
        (
            "commented <iframe srcdoc>",
            r#"<!-- <iframe srcdoc="x"> --><p>漢</p>"#,
        ),
    ] {
        let f = &scan_value(html)["source"]["fonts"];
        assert_eq!(f["outline"], false, "{label}: {html}");
        assert_eq!(f["outlineNonLatin"], false, "{label}: {html}");
    }
}

#[test]
fn source_scan_serif_mono_lang_doctype_and_events_are_chunk_invariant() {
    let cases = [
        (
            "<!doctype html><p style='font-family:sans-serif'>plain</p>",
            false,
            false,
            false,
            Some(("<!DOCTYPE html>", 15usize)),
        ),
        (
            " \n<!-- a --><!----><!DOCTYPE html><style>body{font-family:DM%20Mono,serif}</style>",
            true,
            true,
            false,
            Some(("<!DOCTYPE html>", 34usize)),
        ),
        (
            "  <!-- a -->\n<!DOCTYPE html PUBLIC \"x\"><button onclick='go()'>Roboto   Slab</button>",
            false,
            true,
            true,
            Some(("<!DOCTYPE html PUBLIC \"x\">", 39usize)),
        ),
        (
            "<!DOCTYPE html SYSTEM \"about:legacy-compat\"><p>sans-serifserif</p>",
            false,
            true,
            false,
            Some(("<!DOCTYPE html SYSTEM \"about:legacy-compat\">", 44usize)),
        ),
        (
            "<!doctypes><p>serifsans-serif</p><p class='font-mono'>Book  Antiqua</p>",
            true,
            true,
            false,
            None,
        ),
        (
            "<!-- a --> b --><!doctype html><p>one = 1; sans-serif only</p>",
            false,
            false,
            false,
            None,
        ),
    ];

    for (html, want_mono, want_serif, want_ev, want_dt) in cases {
        let whole = scan_value(html);
        let src = &whole["source"];
        assert_eq!(src["fonts"]["mono"], want_mono, "mono: {html}");
        assert_eq!(src["fonts"]["serif"], want_serif, "serif: {html}");
        assert_eq!(src["eventHandlerAttributes"], want_ev, "ev: {html}");
        match want_dt {
            Some((markup, end)) => {
                assert_eq!(src["doctype"]["markup"], markup, "dt markup: {html}");
                assert_eq!(src["doctype"]["utf8End"], end, "dt end: {html}");
            }
            None => assert!(src["doctype"].is_null(), "dt none: {html}"),
        }
        for chunk_bytes in [1, 2, 3, 5, 7, 16, 64] {
            assert_eq!(
                scan_in_chunks(html, chunk_bytes),
                whole,
                "chunk={chunk_bytes} for {html}"
            );
        }
    }
}

#[test]
fn source_scan_cjk_regions_and_script_numeric_refs() {
    let jp = scan_value("<html lang='ja-JP'><p>x</p></html>");
    assert_eq!(jp["source"]["fonts"]["cjkRegions"], json!(["JP"]));
    let tc = scan_value("<div xml:lang='zh_Hant'>x</div>");
    assert_eq!(tc["source"]["fonts"]["cjkRegions"], json!(["TC"]));
    let neg = scan_value("<div lang='javascript'>x</div>");
    assert_eq!(neg["source"]["fonts"]["cjkRegions"], json!([]));
    let script_ref = scan_value("<script>el.innerHTML = '&#x6F22;';</script>");
    assert_eq!(script_ref["source"]["fonts"]["cjk"], true);
}

#[test]
fn fast_start_tag_classification_matches_full_parse_across_chunks() {
    let base_case =
        "<base href=\"/first/\"><base href=\"/second/\"><template><base href=\"/template/\"></template>";
    check(base_case);
    let v = scan_value(base_case);
    assert_eq!(v["baseHref"], "/first/");
    for chunk in [1usize, 2, 3, 7, 64] {
        assert_eq!(scan_in_chunks(base_case, chunk), v, "chunk={chunk}");
    }

    let guard_case = concat!(
        "<template><meta http-equiv=\"content-security-policy\" content=\"bad\">",
        "<link rel=\"modulepreload\" href=\"/t.js\"></template>",
        "<meta charset=utf-8>",
        "<meta http-equiv=\"content-security-policy\" content=\"ok\">",
        "<link rel=\"preload\" href=\"/p.css\">",
        "<link rel=\"modulepreload\" href=\"/m.js\">",
    );
    check(guard_case);
    let v = scan_value(guard_case);
    assert_eq!(v["metaCsp"], json!(["ok"]));
    assert_eq!(
        v["modulePreloads"],
        json!([{"href": "/m.js", "nonce": null, "integrity": null, "crossOrigin": null}])
    );
    for chunk in [1usize, 2, 3, 7, 64] {
        assert_eq!(scan_in_chunks(guard_case, chunk), v, "chunk={chunk}");
    }

    let simple_case = concat!(
        "<canvas></canvas><ul><li><ol></ol><li></li></ul>",
        "<code></code><samp></samp><pre></pre><kbd></kbd><tt></tt><listing></listing>",
        "<svg/><math/><template><script>t()</script></template><script>y()</script>",
    );
    check(simple_case);
    let v = scan_value(simple_case);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(v["scripts"][0]["body"], "y()");
    assert_eq!(v["source"]["fonts"]["outline"], true);
    assert_eq!(v["source"]["fonts"]["mono"], true);
    assert_eq!(v["source"]["fonts"]["symbols"], true);
    assert_eq!(v["source"]["fonts"]["symbols2"], true);
    for chunk in [1usize, 2, 3, 7, 64] {
        assert_eq!(scan_in_chunks(simple_case, chunk), v, "chunk={chunk}");
    }

    let foreign_case = concat!(
        "<svg><path d=\"M0 0\"/><p>breakout</p><script>afterBreakout()</script></svg>",
        "<svg><foreignObject><p>inside</p></foreignObject><text>漢</text></svg>",
    );
    check(foreign_case);
    let v = scan_value(foreign_case);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(v["scripts"][0]["body"], "afterBreakout()");
    assert_eq!(v["source"]["fonts"]["outline"], true);
    assert_eq!(v["source"]["fonts"]["outlineNonLatin"], true);
    for chunk in [1usize, 2, 3, 7, 64] {
        assert_eq!(scan_in_chunks(foreign_case, chunk), v, "chunk={chunk}");
    }

    let attr_case = concat!(
        "<div class=\"font-mono\" lang=\"ja\" xml:lang=\"zh-TW\" title=\"漢\">",
        "&amp; &#x6F22;</div><style>/* monospace */</style><p>café</p>",
    );
    check(attr_case);
    let v = scan_value(attr_case);
    assert_eq!(v["source"]["fonts"]["mono"], true);
    assert_eq!(v["source"]["fonts"]["cjkRegions"], json!(["JP", "TC"]));
    assert_eq!(v["source"]["fonts"]["cjk"], true);
    for chunk in [1usize, 2, 3, 7, 16, 64] {
        assert_eq!(scan_in_chunks(attr_case, chunk), v, "chunk={chunk}");
    }
}

#[test]
fn attr_metadata_prefilter_negative_controls() {
    let non_matching = concat!(
        "<div open option object loading list left xmlns xlink:href ",
        "color content crossorigin src span sandbox>text</div>",
    );
    let v = scan_value(non_matching);
    assert_eq!(v["source"]["eventHandlerAttributes"], false);
    assert_eq!(v["source"]["fonts"]["mono"], false);
    assert_eq!(v["source"]["fonts"]["cjkRegions"], json!([]));
    for chunk in [1usize, 2, 7, 64] {
        assert_eq!(scan_in_chunks(non_matching, chunk), v, "chunk={chunk}");
    }

    let matching = concat!(
        "<div ONCLICK=\"go()\" LANG=\"ja-JP\" XML:LANG=\"zh-TW\" ",
        "CLASS=\"font-mono\" STYLE=\"font-family:monospace\">",
        "<span title=\"漢\">&amp; &#x6F22;</span></div>",
    );
    check(matching);
    let v = scan_value(matching);
    assert_eq!(v["source"]["eventHandlerAttributes"], true);
    assert_eq!(v["source"]["fonts"]["mono"], true);
    assert_eq!(v["source"]["fonts"]["cjkRegions"], json!(["JP", "TC"]));
    assert_eq!(v["source"]["fonts"]["cjk"], true);
    for chunk in [1usize, 2, 3, 7, 16, 64] {
        assert_eq!(scan_in_chunks(matching, chunk), v, "chunk={chunk}");
    }

    let weird = "<div on-x=\"1\" on=\"2\">x</div>";
    assert_eq!(scan_value(weird)["source"]["eventHandlerAttributes"], false);
}

#[test]
fn xhtml_cdata_content_keeps_refs_literal() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body><script>var a = &quot;x&quot;;<![CDATA[var b = \"&quot;\";]]>",
        "</script></body></html>",
    );
    check(html);
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert_eq!(body, "var a = \"x\";var b = \"&quot;\";");
}

#[test]
fn xhtml_ref_window_edge_lands_mid_character() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body><script>var s = \"&京都府京都市京都区;\" + (a &amp;&amp; b);",
        "</script></body></html>",
    );
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert!(
        body.contains("\"&京都府京都市京都区;\""),
        "text mangled: {body:?}"
    );
    assert!(body.contains("(a && b)"), "refs lost: {body:?}");
}

#[test]
fn xhtml_unknown_and_bare_ampersands_survive() {
    let html = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title>",
        "</head><body><script><![CDATA[if (a && b) f(&nope; &verylongentityname;);]]>",
        "</script></body></html>",
    );
    let v = scan_value(html);
    let body = v["scripts"][0]["body"].as_str().unwrap();
    assert_eq!(body, "if (a && b) f(&nope; &verylongentityname;);");
}

#[test]
fn html_document_still_ignores_self_closing_raw_text() {
    let html = concat!(
        "<!DOCTYPE html><html><head><title>t</title>",
        "<script src=\"a.js\" />",
        "<script src=\"b.js\"></script>",
        "</head><body>&lt;kept&gt;<script>x(&lt;1);</script></body></html>",
    );
    check(html);
    let v = scan_value(html);
    let scripts = v["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 2, "unexpected script split: {scripts:?}");
    assert_eq!(scripts[1]["body"], "x(&lt;1);", "refs must stay verbatim");
}

#[test]
fn rcdata_and_rawtext_containers_do_not_leak() {
    check(concat!(
        "<textarea><script>notAScript()</script></textarea>",
        "<style>/* <script>alsoNot()</script> */</style>",
        "<xmp><iframe src=nope.html></iframe></xmp>",
        "<noembed><script>nope()</script></noembed>",
        "<script>yes()</script>",
    ));
}

#[test]
fn crossorigin_variants() {
    let v = scan_value(concat!(
        "<script src=a.js crossorigin></script>",
        "<script src=b.js crossorigin=anonymous></script>",
        "<script src=c.js></script>",
    ));
    assert_eq!(v["scripts"][0]["crossOrigin"], "");
    assert_eq!(v["scripts"][1]["crossOrigin"], "anonymous");
    assert_eq!(v["scripts"][2]["crossOrigin"], Value::Null);
}

#[test]
fn integrity_and_nonce_are_carried() {
    let v = scan_value(concat!(
        "<script src=a.js integrity=\"sha384-AAA\" crossorigin=anonymous></script>",
        "<script src=b.js integrity=\"  \"></script>",
        "<script nonce=\"r4nd0m\">inline()</script>",
        "<script src=c.js></script>",
    ));
    assert_eq!(v["scripts"][0]["integrity"], "sha384-AAA");
    assert_eq!(v["scripts"][0]["nonce"], Value::Null);
    assert_eq!(v["scripts"][1]["integrity"], Value::Null);
    assert_eq!(v["scripts"][2]["nonce"], "r4nd0m");
    assert_eq!(v["scripts"][3]["integrity"], Value::Null);
}

#[test]
fn modulepreload_links_follow_html_tokenization() {
    let cases: &[(&str, Value)] = &[
        (
            r#"<link data-note=">" rel="modulepreload" href="/a.js?x=1&amp;y=2" integrity="sha384-test" crossorigin="use-credentials">"#,
            json!([{"href": "/a.js?x=1&y=2", "nonce": null, "integrity": "sha384-test", "crossOrigin": "use-credentials"}]),
        ),
        (
            r#"<link rel="ModulePreload" as="script" href="/case.js" nonce="n1">"#,
            json!([{"href": "/case.js", "nonce": "n1", "integrity": null, "crossOrigin": null}]),
        ),
        (
            concat!(
                r#"<script>var s = '<link rel="modulepreload" href="/script.js">';</script>"#,
                r#"<!-- <link rel="modulepreload" href="/comment.js"> -->"#,
                r#"<template><link rel="modulepreload" href="/template.js"></template>"#,
                r#"<svg><link rel="modulepreload" href="/svg.js"></svg>"#,
                r#"<link rel="preload" as="script" href="/classic.js">"#,
                r#"<link rel="modulepreload" as="style" href="/style.css">"#,
            ),
            json!([]),
        ),
    ];
    for (html, expected) in cases {
        check(html);
        assert_eq!(
            scan_value(html)["modulePreloads"],
            *expected,
            "modulePreloads for:\n{html}"
        );
    }
}

#[test]
fn meta_csp_is_captured_in_document_order() {
    let v = scan_value(concat!(
        "<meta charset=utf-8>",
        "<meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'self'\">",
        "<meta http-equiv=\"Content-Security-Policy-Report-Only\" content=\"script-src 'none'\">",
        "<meta http-equiv=\"content-security-policy\" content=\"default-src https:\">",
        "<template><meta http-equiv=\"content-security-policy\" content=\"script-src 'none'\"></template>",
    ));
    let csp = v["metaCsp"].as_array().unwrap();
    assert_eq!(csp.len(), 2);
    assert_eq!(csp[0], "script-src 'self'");
    assert_eq!(csp[1], "default-src https:");
}

// html5ever's tokenizer drops a leading U+FEFF on every `feed`, and the scanner feeds it once per
// chunk, so only the document's own first character is a BOM: one that starts a later chunk is
// part of the script text.
#[test]
fn a_byte_order_mark_inside_the_document_survives_chunking() {
    let html = "<script>window.x='aaa\u{feff}'</script>";
    let whole = scan_value(html);
    assert_eq!(
        scan_in_chunks(html, html.len()),
        whole,
        "one push reads the document"
    );
    let boundary = "<script>window.x='aaa".len();
    assert_eq!(
        scan_in_chunks(html, boundary),
        whole,
        "a U+FEFF that starts the second chunk is script text"
    );
}

#[test]
fn source_scan_review_regressions() {
    // 1. <svg><style> monospace sets mono=true across chunk boundaries.
    let svg_style = "<svg><style>text{font-family:monospace}</style><text>x</text></svg>";
    assert_eq!(scan_value(svg_style)["source"]["fonts"]["mono"], true);
    for chunk in [1usize, 3, 16, 64] {
        assert_eq!(
            scan_in_chunks(svg_style, chunk)["source"]["fonts"]["mono"],
            true
        );
    }

    // 2. <svg><foreignObject> without <text> stays lazy; Latin <text> keeps non-Latin lazy.
    let fo_only = r#"<svg viewBox="0 0 24 24"><foreignObject width="24" height="24"><span>i</span></foreignObject></svg>"#;
    assert_eq!(scan_value(fo_only)["source"]["fonts"]["outline"], false);
    assert_eq!(
        scan_value(fo_only)["source"]["fonts"]["outlineNonLatin"],
        false
    );
    let fo_text = r#"<svg viewBox="0 0 24 24"><foreignObject><span>i</span></foreignObject><text>a</text></svg><p>漢</p>"#;
    assert_eq!(scan_value(fo_text)["source"]["fonts"]["outline"], true);
    assert_eq!(
        scan_value(fo_text)["source"]["fonts"]["outlineNonLatin"],
        false
    );

    // 3. `sans-serif` never false-positives when tail/chunk boundaries land inside `sans-`.
    let short_sans = format!("XXXXsans-serif{}", "-".repeat(26));
    assert_eq!(scan_value(&short_sans)["source"]["fonts"]["serif"], false);
    for chunk in [1usize, 2, 3, 5, 16, 32] {
        assert_eq!(
            scan_in_chunks(&short_sans, chunk)["source"]["fonts"]["serif"],
            false
        );
    }
    for pad in 32725..=32742 {
        let prod_sans = format!("{}sans-serif{}", "a".repeat(pad), "-".repeat(40));
        assert_eq!(
            scan_in_chunks(&prod_sans, 32768)["source"]["fonts"]["serif"],
            false,
            "prod chunk pad={pad}"
        );
    }

    // 4. Unicode JS `\s` (NBSP) between two-word serif and DM Mono tokens.
    for html in ["<p>Roboto\u{00A0}Slab</p>", "<p>Book\u{00A0}Antiqua</p>"] {
        assert_eq!(scan_value(html)["source"]["fonts"]["serif"], true);
        for chunk in [1usize, 3, 7, 16] {
            assert_eq!(
                scan_in_chunks(html, chunk)["source"]["fonts"]["serif"],
                true
            );
        }
    }
    let nbsp_mono = "<p class=\"DM\u{00A0}Mono\">x</p>";
    assert_eq!(scan_value(nbsp_mono)["source"]["fonts"]["mono"], true);

    // 5. Wide separator run in `DM   Mono` across a 64 KiB style boundary.
    let style_dm = format!(
        "<style>{}DM{}Mono{}</style>",
        "x".repeat(65527),
        " ".repeat(33),
        "y".repeat(10)
    );
    assert_eq!(scan_value(&style_dm)["source"]["fonts"]["mono"], true);
    assert_eq!(
        scan_in_chunks(&style_dm, 32768)["source"]["fonts"]["mono"],
        true
    );

    // 6. Unterminated/oversized doctype body is bounded and returns null.
    let huge_doctype = format!("<!doctype html {}", "a".repeat(8192));
    assert_eq!(scan_value(&huge_doctype)["source"]["doctype"], Value::Null);
    let sys_two = r#"<!doctype html system "x" "y"><p>x"#;
    assert_eq!(
        scan_value(sys_two)["source"]["doctype"]["markup"],
        r#"<!DOCTYPE html SYSTEM "x">"#
    );

    // 7. Leading `=` before an attribute name must not swallow a following `on*` attribute.
    let eq_before_on = "<img src=x = onerror=alert(1)>";
    assert_eq!(
        scan_value(eq_before_on)["source"]["eventHandlerAttributes"],
        true
    );
    assert_eq!(
        scan_in_chunks(eq_before_on, 2)["source"]["eventHandlerAttributes"],
        true
    );

    // 8. Duplicate attributes keep only the first occurrence per HTML5.
    for html in [
        "<div class=x class=font-mono>hi</div>",
        "<div title=\"x\" title=\"\u{4E2D}\u{6587}\">hi</div>",
        "<div lang=\"en\" lang=\"ja\">hi</div>",
    ] {
        let whole = scan_value(html);
        assert_eq!(whole["source"]["fonts"]["mono"], false, "{html}");
        assert_eq!(whole["source"]["fonts"]["cjk"], false, "{html}");
        assert_eq!(whole["source"]["fonts"]["cjkRegions"], json!([]), "{html}");
        for chunk in [1usize, 3, 16] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }

    // 9. Long `lang` attribute value stays chunk-invariant across the prolog boundary.
    let long_lang = format!(r#"<div lang="ja{}">hi</div>"#, " ".repeat(498));
    let expected_ja = json!(["JP"]);
    assert_eq!(
        scan_value(&long_lang)["source"]["fonts"]["cjkRegions"],
        expected_ja
    );
    for chunk in [1usize, 2, 16, 512] {
        assert_eq!(
            scan_in_chunks(&long_lang, chunk)["source"]["fonts"]["cjkRegions"],
            expected_ja,
            "long_lang chunk={chunk}"
        );
    }

    // 10. Quoted attribute values normalize CR/CRLF -> LF and NUL -> U+FFFD like html5ever.
    for (html, key, field, expected) in [
        ("<iframe id=\"a\rb\"></iframe>", "iframes", "id", "a\nb"),
        ("<iframe id=\"a\r\nb\"></iframe>", "iframes", "id", "a\nb"),
        (
            "<iframe id=\"a\0b\"></iframe>",
            "iframes",
            "id",
            "a\u{FFFD}b",
        ),
        ("<iframe src=\"a\rb\"></iframe>", "iframes", "src", "a\nb"),
        (
            "<iframe src=\"a\0b\"></iframe>",
            "iframes",
            "src",
            "a\u{FFFD}b",
        ),
        (
            "<script nonce=\"a\rb\">1</script>",
            "scripts",
            "nonce",
            "a\nb",
        ),
        (
            "<script nonce=\"a\0b\">1</script>",
            "scripts",
            "nonce",
            "a\u{FFFD}b",
        ),
    ] {
        check(html);
        let whole = scan_value(html);
        assert_eq!(whole[key][0][field], expected, "{html}");
        for chunk in [1usize, 7, 64] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }

    // 11. Single tag with >4096 unique attrs stays bounded and still flags later `on*` handlers.
    let mut wide_tag = String::from("<div ");
    for i in 0..5_000u32 {
        use std::fmt::Write;
        let _ = write!(wide_tag, "a{i}=1 ");
    }
    wide_tag.push_str("onclick=x></div>");
    assert_eq!(
        scan_value(&wide_tag)["source"]["eventHandlerAttributes"],
        true
    );

    // 12. Foreign-content HTML breakout tags restore template inertness and meta CSP.
    let breakout = concat!(
        "<svg><p>",
        "<template><script>window.pwned=1</script></template>",
        "<meta http-equiv=\"content-security-policy\" content=\"script-src 'none'\">",
    );
    check(breakout);
    let breakout_scan = scan_value(breakout);
    assert_eq!(breakout_scan["scripts"].as_array().unwrap().len(), 0);
    assert_eq!(breakout_scan["metaCsp"], json!(["script-src 'none'"]));
    // Negative control: `<p>` inside `<svg><foreignObject>` does not break out of `<svg>`.
    let fo_p = "<svg><foreignObject><p>hi</p></foreignObject><text>a</text></svg><p>漢</p>";
    assert_eq!(scan_value(fo_p)["source"]["fonts"]["outline"], true);
    assert_eq!(
        scan_value(fo_p)["source"]["fonts"]["outlineNonLatin"],
        false
    );
    let fo_p_non_latin = "<svg><foreignObject><p>hi</p></foreignObject><text>漢</text></svg>";
    assert_eq!(
        scan_value(fo_p_non_latin)["source"]["fonts"]["outline"],
        true
    );
    assert_eq!(
        scan_value(fo_p_non_latin)["source"]["fonts"]["outlineNonLatin"],
        true
    );

    // 13. Real `<canvas>` and `<iframe srcdoc>` inside `<svg><foreignObject>` / `<math><mtext>`
    // request full outlines.
    for html in [
        "<svg><foreignObject><canvas id=c></canvas></foreignObject></svg>",
        "<svg><foreignObject><div><canvas></canvas></div></foreignObject></svg>",
        "<math><mtext><canvas></canvas></mtext></math>",
        r#"<svg><foreignObject><iframe srcdoc="<canvas></canvas>"></iframe></foreignObject></svg>"#,
    ] {
        let f = &scan_value(html)["source"]["fonts"];
        assert_eq!(f["outline"], true, "{html}");
        assert_eq!(f["outlineNonLatin"], true, "{html}");
    }

    // 14. XHTML `<script>` scans unescaped markup for `on*=` handlers (xml5ever parses them as
    // elements), while `<![CDATA[...]]>`, comments, PIs, and HTML `<script>` stay false.
    let xhtml_hdr = "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" \"http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd\">";
    for xhtml in [
        format!("{xhtml_hdr}<html><body><script>var s=\"<div onclick=x()>\";</script></body></html>"),
        format!("{xhtml_hdr}<html><body><script type=\"text/plain\"><span onmouseover=\"f()\"></span></script></body></html>"),
        format!("{xhtml_hdr}<html><body><script src=\"a.js\"><img onerror=\"g()\"/></script></body></html>"),
        format!("{xhtml_hdr}<html><body><script type=\"text/plain\"><!-- <![CDATA[ --><div onclick=\"x()\"></div></script></body></html>"),
        format!("{xhtml_hdr}<html><body><script type=\"text/plain\"><?pi <![CDATA[ ?><div onclick=\"x()\"></div></script></body></html>"),
    ] {
        assert_eq!(
            scan_value(&xhtml)["source"]["eventHandlerAttributes"],
            true,
            "{xhtml}"
        );
    }
    for neg in [
        format!("{xhtml_hdr}<html><body><script><![CDATA[var s=\"<div onclick=x()>\";]]></script></body></html>"),
        format!("{xhtml_hdr}<html><body><script type=\"text/plain\"><!-- <div onclick=\"x()\"></div> --></script></body></html>"),
        format!("{xhtml_hdr}<html><body><script type=\"text/plain\"><?pi <div onclick=\"x()\"></div> ?></script></body></html>"),
        "<!DOCTYPE html><script>var s=\"<div onclick=x()>\";</script>".to_string(),
    ] {
        assert_eq!(
            scan_value(&neg)["source"]["eventHandlerAttributes"],
            false,
            "{neg}"
        );
    }

    // 15. Arabic/Hebrew/Armenian/Syriac 2-byte UTF-8 fast-skip keeps exact script flags.
    for (html, expected_scripts) in [
        ("<p>مرحبا بالعالم مرحبا بالعالم</p>", json!(["Arab"])),
        ("<p>שלום עולם שלום עולם</p>", json!(["Hebr"])),
        ("<p>Բարև աշխարհ Բարև աշխարհ</p>", json!(["Armn"])),
        ("<p>مرحبا שלום Բարև</p>", json!(["Arab", "Hebr", "Armn"])),
        ("<p>ܫܠܡܐ ޝުކުރިއްޔާ</p>", json!([])),
    ] {
        let whole = scan_value(html);
        assert_eq!(
            whole["source"]["fonts"]["scripts"], expected_scripts,
            "{html}"
        );
        assert_eq!(
            scan_in_chunks(html, 5)["source"]["fonts"]["scripts"],
            expected_scripts
        );
    }

    // 16. `has_mono_face` across alignment offsets 0..=32 (SIMD128 on wasm32, scalar on host).
    for offset in 0..=32usize {
        let pad = "a".repeat(offset);
        for token in [
            "monospace",
            "FONT-MONO",
            "DM Mono",
            "DM+Mono",
            "DM%20Mono",
            "dm\t  mono",
        ] {
            let html = format!("<style>{pad}/* {token} */</style>");
            assert_eq!(
                scan_value(&html)["source"]["fonts"]["mono"],
                true,
                "offset={offset} token={token}"
            );
        }
        for neg in ["monopoly", "DMMono", "font_mono", "mono"] {
            let html = format!("<style>{pad}/* {neg} */</style>");
            assert_eq!(
                scan_value(&html)["source"]["fonts"]["mono"],
                false,
                "neg offset={offset} token={neg}"
            );
        }
    }
}

#[test]
fn cdata_inside_integration_point_is_scanned_and_not_markup() {
    let script_in_cdata =
        "<svg><foreignObject><![CDATA[1 > 0 <script src=evil.js></script>]]></foreignObject></svg>";
    check(script_in_cdata);
    assert_eq!(
        scan_value(script_in_cdata)["scripts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    assert_eq!(
        scan_value("<svg><foreignObject><![CDATA[😀]]></foreignObject></svg>")["source"]["fonts"]
            ["emoji"],
        true
    );
    assert_eq!(
        scan_value("<svg><desc><![CDATA[漢字]]></desc></svg>")["source"]["fonts"]["cjk"],
        true
    );
    assert_eq!(
        scan_value("<math><mtext><![CDATA[漢]]></mtext></math>")["source"]["fonts"]["cjk"],
        true
    );

    // Negative control: once an HTML child is open inside `<foreignObject>`, the current node
    // is HTML, so `<![CDATA[` is a bogus comment up to `>` and a trailing script executes.
    let html_child_cdata = "<svg><foreignObject><div><![CDATA[1 > 0 <script src=real.js></script>]]></div></foreignObject></svg>";
    check(html_child_cdata);
    assert_eq!(
        scan_value(html_child_cdata)["scripts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn implicit_html_closes_inside_integration_points_keep_foreign_scope() {
    let cases = [
        "<svg><foreignObject><ul><li>a<li>b</li></ul></foreignObject><script/></svg><script>window.x=1</script>",
        "<svg><foreignObject><p>a<div>b</div></foreignObject><script/></svg><script>window.x=1</script>",
        "<svg><foreignObject><dl><dt>a<dd>b</dl></foreignObject><script/></svg><script>window.x=1</script>",
        "<svg><foreignObject><h1>a<h2>b</h2></foreignObject><script/></svg><script>window.x=1</script>",
        "<svg><foreignObject><select><option>a<option>b</select></foreignObject><script/></svg><script>window.x=1</script>",
        "<svg><foreignObject><button>a<button>b</button></foreignObject><script/></svg><script>window.x=1</script>",
    ];
    for html in cases {
        check(html);
        let whole = scan_value(html);
        let scripts = whole["scripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 1, "{html}: {whole}");
        assert_eq!(scripts[0]["body"], "window.x=1", "{html}: {whole}");
        for chunk in [1usize, 7, 64] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }
}

#[test]
fn doc_scanner_push_split_keeps_emoji_before_orphan_continuation_byte() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"<title>");
    raw.extend(std::iter::repeat_n(b' ', 501));
    raw.extend_from_slice("😀".as_bytes());
    raw.push(0x80);
    raw.extend_from_slice(b"</title>");
    let mut scanner = crate::dom::scan::DocScanner::new();
    scanner.push(&raw);
    let scan: Value = serde_json::from_str(&scanner.finish()).expect("scan JSON parses");
    let expected = format!("{}😀\u{FFFD}", " ".repeat(501));
    assert_eq!(scan["title"], expected);
}

#[test]
fn source_scan_keeps_valid_doctype_past_the_raw_buffer_limit() {
    let html = format!("<!doctype html{}><p>ok</p>", " ".repeat(4096));
    let whole = scan_value(&html);
    assert_eq!(whole["source"]["doctype"]["markup"], "<!DOCTYPE html>");
    assert_eq!(whole["source"]["doctype"]["utf8End"], 4111);
    for chunk in [1usize, 17, 512, html.len()] {
        assert_eq!(
            scan_in_chunks(&html, chunk),
            whole,
            "chunk={chunk} for long doctype"
        );
    }

    let public = format!(
        "<!doctype html PUBLIC \"-//W3C//DTD HTML 4.01//EN\"{}>",
        " ".repeat(4096)
    );
    assert_eq!(
        scan_value(&public)["source"]["doctype"]["markup"],
        r#"<!DOCTYPE html PUBLIC "-//W3C//DTD HTML 4.01//EN">"#
    );
}

#[test]
fn integration_point_close_does_not_desync_foreign_scope() {
    for html in [
        "<svg><desc></svg></desc><textarea><script>alert(1)</script></textarea>",
        "<svg><title></svg></title><title><script>alert(1)</script></title>",
        "<math><mtext></math></mtext><textarea><script>alert(1)</script></textarea>",
        "<svg><desc><p>a</svg></desc><textarea><script>alert(1)</script></textarea>",
        "<svg><foreignObject><span></foreignObject></svg><textarea><script>alert(1)</script></textarea>",
    ] {
        check(html);
        assert_eq!(
            scan_value(html)["scripts"].as_array().unwrap().len(),
            0,
            "{html}"
        );
    }
}

#[test]
fn foreign_end_tag_breakouts_and_mglyph_stay_spec_aligned() {
    for html in [
        "<svg></br><iframe src=f.html></iframe>",
        "<svg></br><title>real title</title>",
        "<svg></br><base href=/b/>",
        r#"<svg></p><script>var a = "<div>x</script>"#,
        "<math><mi><mglyph><iframe src=i.html></iframe></mglyph></mi></math>",
        r#"<math><mi><malignmark><noframes><plaintext><mo><meta http-equiv=content-security-policy content="default-src 'none'">"#,
    ] {
        check(html);
    }
    assert_eq!(
        scan_value("<svg></br><iframe src=f.html></iframe>")["iframes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        scan_value("<math><mi><mglyph><iframe src=i.html></iframe></mglyph></mi></math>")
            ["iframes"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        scan_value(
            r#"<math><mi><malignmark><noframes><plaintext><mo><meta http-equiv=content-security-policy content="default-src 'none'">"#
        )["metaCsp"],
        json!(["default-src 'none'"])
    );

    for html in [
        "<math><mi><keygen><mglyph><iframe src=i.html></iframe></mglyph></mi></math>",
        "<math><mtext><td><malignmark><iframe src=i.html></iframe></malignmark></mtext></math>",
        "<math><mo><image><mglyph><iframe src=i.html></iframe></mglyph></mo></math>",
        "<math><mn><basefont><mglyph><iframe src=i.html></iframe></mglyph></mn></math>",
        "<math><ms><body><mglyph><iframe src=i.html></iframe></mglyph></ms></math>",
    ] {
        check(html);
        assert_eq!(
            scan_value(html)["iframes"].as_array().unwrap().len(),
            0,
            "{html}"
        );
    }

    // Negative control: a real stacking HTML child (`<span>`) leaves direct MathML text
    // integration, so `<mglyph>` is parsed as HTML and nested HTML tags stay in HTML mode.
    let stacking_csp = r#"<math><mi><span><mglyph><meta http-equiv=content-security-policy content="default-src 'none'"></mglyph></span></mi></math>"#;
    check(stacking_csp);
    assert_eq!(
        scan_value(stacking_csp)["metaCsp"],
        json!(["default-src 'none'"])
    );
    let stacking_iframe =
        "<math><mi><span><mglyph><iframe src=i.html></iframe></mglyph></span></mi></math>";
    assert_eq!(
        scan_value(stacking_iframe)["iframes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn mismatched_foreign_end_tags_stay_linear() {
    let n = 20_000;
    let nested = format!("{}{}", "<svg>".repeat(n), "</math>".repeat(n));
    assert_eq!(scan_value(&nested)["scripts"].as_array().unwrap().len(), 0);
    let behind_style = format!(
        "<svg><desc></svg></desc><style>{}{}",
        "<svg>".repeat(n),
        "</math>".repeat(n)
    );
    assert_eq!(
        scan_value(&behind_style)["scripts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn foreign_template_end_tag_does_not_close_html_template() {
    let html =
        "<template><svg><template></template><script>window.pwned=1</script></svg></template>";
    check(html);
    let v = scan_value(html);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 0, "{v}");
    for chunk in [1usize, 7, 64] {
        assert_eq!(scan_in_chunks(html, chunk), v, "chunk={chunk}");
    }
}

#[test]
fn integration_template_close_unwinds_open_html_children() {
    let html = "<svg><foreignObject><template><div></template><![CDATA[]><script>alert(1)</script>]]></foreignObject></svg>";
    check(html);
    let v = scan_value(html);
    assert_eq!(v["scripts"].as_array().unwrap().len(), 0, "{v}");
    for chunk in [1usize, 7, 64] {
        assert_eq!(scan_in_chunks(html, chunk), v, "chunk={chunk}");
    }
}

#[test]
fn foreign_template_end_tag_closes_enclosing_html_template() {
    let cases = [
        "<template><svg></template><script>window.x=1</script>",
        "<template><math></template><script>window.x=1</script>",
        "<svg><foreignObject><template></foreignObject></template></svg><script>window.x=1</script>",
        "<svg><foreignObject><div><template></div></foreignObject></template></svg><script>window.x=1</script>",
        "<svg><foreignObject><template><svg></template></foreignObject><script/></svg><script>window.x=1</script>",
    ];
    for html in cases {
        check(html);
        let whole = scan_value(html);
        let scripts = whole["scripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 1, "{html}: {whole}");
        assert_eq!(scripts[0]["body"], "window.x=1", "{html}: {whole}");
        for chunk in [1usize, 7, 64] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }
}

#[test]
fn xhtml_cdata_text_is_scanned_for_fonts() {
    let cjk =
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p><![CDATA[漢字]]></p></body></html>";
    let emoji =
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p><![CDATA[😀]]></p></body></html>";
    let arab =
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><p><![CDATA[مرحبا]]></p></body></html>";
    assert_eq!(scan_value(cjk)["source"]["fonts"]["cjk"], true);
    assert_eq!(scan_value(emoji)["source"]["fonts"]["emoji"], true);
    assert!(scan_value(arab)["source"]["fonts"]["scripts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|script| script.as_str() == Some("Arab")));
    for html in [cjk, emoji, arab] {
        let whole = scan_value(html);
        for chunk in [1usize, 7, 64] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }
}

#[test]
fn integration_scope_barriers_ignore_broad_special_tags() {
    let html =
        "<svg><text>a</text><foreignObject><div><section></div></foreignObject></svg><p>漢</p>";
    check(html);
    assert_eq!(
        scan_value(html)["source"]["fonts"]["outlineNonLatin"],
        false
    );
}

#[test]
fn integration_end_tags_use_html_rules() {
    let html = "<svg><text>a</text><foreignObject><desc>x</desc></foreignObject></svg><p>漢</p>";
    check(html);
    let v = scan_value(html);
    assert_eq!(v["source"]["fonts"]["outline"], true, "{v}");
    assert_eq!(v["source"]["fonts"]["outlineNonLatin"], false, "{v}");
}

#[test]
fn integration_second_select_replaces_first() {
    let html = "<svg><foreignObject><select><select><![CDATA[😀]]></foreignObject></svg>";
    check(html);
    assert_eq!(scan_value(html)["source"]["fonts"]["emoji"], false);
}

#[test]
fn deeply_nested_integration_html_divs_stay_linear() {
    let mut html = String::from("<svg><foreignObject>");
    for _ in 0..20_000 {
        html.push_str("<div>");
    }
    for _ in 0..20_000 {
        html.push_str("</span>");
    }
    html.push_str("<script>run()</script></foreignObject></svg>");
    let v = scan_value(&html);
    let scripts = v["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 1, "{v}");
    assert_eq!(scripts[0]["body"], "run()");
    assert_eq!(v["source"]["fonts"]["outline"], false);
}

#[test]
fn integration_form_end_tag_preserves_descendants() {
    let html = r#"<svg><foreignObject><form><div></form></foreignObject></svg></div></foreignObject><script>var s="</div>";</script>"#;
    check(html);
    let v = scan_value(html);
    let scripts = v["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 1, "{v}");
    assert_eq!(scripts[0]["body"], r#"var s="";"#);

    let iframe_html =
        "<svg><foreignObject><form><div></form></foreignObject></svg><iframe src=x></iframe>";
    check(iframe_html);
    let iframes = scan_value(iframe_html)["iframes"].clone();
    assert_eq!(iframes.as_array().unwrap().len(), 1);
    assert_eq!(iframes[0]["src"], "x");
}

#[test]
fn deeply_nested_unclosed_foreign_elements_match_full_parse() {
    let html = format!(
        "<svg>{}<script>inside()</script>{}<script>after()</script>",
        "<g>".repeat(500),
        "</g>".repeat(500)
    );
    check(&html);
    let value = scan_value(&html);
    let scripts = value["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 2, "{value}");
    assert_eq!(scripts[0]["body"], "inside()");
    assert_eq!(scripts[1]["body"], "after()");

    // Unclosed foreign elements accumulate without allocating integration-HTML state.
    let unclosed = format!("<svg>{}<script>inside()</script>", "<g>".repeat(20_000));
    let value = scan_value(&unclosed);
    let scripts = value["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 1, "{value}");
    assert_eq!(scripts[0]["body"], "inside()");
    assert_eq!(value["source"]["fonts"]["outline"], false);
}

#[test]
fn lazy_integration_html_tracks_foreign_object_children() {
    // An open HTML child switches the current node to HTML, so CDATA is a bogus comment and the
    // trailing script is a real script.
    let open_child = "<svg><foreignObject><div><![CDATA[1 > 0 <script src=real.js></script>]]></div></foreignObject></svg>";
    check(open_child);
    assert_eq!(
        scan_value(open_child)["scripts"].as_array().unwrap().len(),
        1
    );

    // After the HTML child closes, the integration point returns to foreign content: the same
    // CDATA is text, not markup, and no script is found.
    let closed_child = "<svg><foreignObject><div></div><![CDATA[1 > 0 <script src=evil.js></script>]]></foreignObject></svg>";
    check(closed_child);
    assert_eq!(
        scan_value(closed_child)["scripts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Implied closes inside the integration point keep tracking: `<p><div>` closes `p`, and
    // `</div>` clears the HTML stack back to foreign content.
    let implied = "<svg><foreignObject><p>a<div>b</div><![CDATA[<script src=evil.js></script>]]></foreignObject></svg>";
    check(implied);
    assert_eq!(scan_value(implied)["scripts"].as_array().unwrap().len(), 0);
}

#[test]
fn uppercase_attrs_and_mixed_case_tags_match_lowercase_scan() {
    let cases = [
        (
            r#"<div ONCLICK="f()" LANG="ja" CLASS="font-mono"><p>hi</p></div>"#,
            r#"<div onclick="f()" lang="ja" class="font-mono"><p>hi</p></div>"#,
        ),
        (
            r#"<div STYLE="font-family:monospace" XML:LANG="zh-TW">x</div>"#,
            r#"<div style="font-family:monospace" xml:lang="zh-TW">x</div>"#,
        ),
        (
            r#"<LINK REL="MODULEPRELOAD" HREF="/a.js"><IFRAME SRC="x.html"></IFRAME><META HTTP-EQUIV="Content-Security-Policy" CONTENT="default-src 'self'">"#,
            r#"<link rel="MODULEPRELOAD" href="/a.js"><iframe src="x.html"></iframe><meta http-equiv="Content-Security-Policy" content="default-src 'self'">"#,
        ),
        (
            r#"<SVG><TEXT>漢</TEXT></SVG>"#,
            r#"<svg><text>漢</text></svg>"#,
        ),
    ];
    for (upper, lower) in cases {
        check(upper);
        assert_eq!(scan_value(upper), scan_value(lower), "{upper}");
    }
}

#[test]
fn deferred_formatting_element_reconstruction_and_adoption_preserve_attrs() {
    let cases = [
        // Reconstructed across `<p>` implicit close with multiple attributes.
        (
            r#"<p><b class="x" data-k="v">one</p><p>two</b></p>"#,
            r#"<p><b class="x" data-k="v">one</b></p><p><b class="x" data-k="v">two</b></p>"#,
        ),
        // Adoption agency splits `<a>` and preserves its `href` on both halves.
        (
            r#"<p><a href="1">x<a href="2">y</a></p>"#,
            r#"<p><a href="1">x</a><a href="2">y</a></p>"#,
        ),
        // Noah's Ark clause caps identical active formatting entries at 3.
        (
            r#"<p><b class="a"><b class="a"><b class="a"><b class="a">one</p><p>two</p>"#,
            r#"<p><b class="a"><b class="a"><b class="a"><b class="a">one</b></b></b></b></p><p><b class="a"><b class="a"><b class="a">two</b></b></b></p>"#,
        ),
    ];
    for (input, expected_body_inner) in cases {
        let dom = crate::DomHandle::new(input, "https://example.test/");
        let body = dom.query_selector("body").unwrap() as u32;
        assert_eq!(dom.inner_html(body), expected_body_inner, "{input}");
    }
}

#[test]
fn noahs_ark_compares_names_and_attrs_without_touching_other_deferred_entries() {
    let cases = [
        // Nested same-name entries with reordered equivalent attributes cap at 3.
        (
            r#"<p><b class="a" id="1"><b id="1" class="a"><b class="a" id="1"><b id="1" class="a">one</p><p>two</p>"#,
            r#"<p><b class="a" id="1"><b id="1" class="a"><b class="a" id="1"><b id="1" class="a">one</b></b></b></b></p><p><b id="1" class="a"><b class="a" id="1"><b id="1" class="a">two</b></b></b></p>"#,
        ),
        // Different attributes are distinct entries; only the repeated attributes are capped.
        (
            r#"<p><b class="a"><b class="b"><b class="a"><b class="a"><b class="a">one</p><p>two</p>"#,
            r#"<p><b class="a"><b class="b"><b class="a"><b class="a"><b class="a">one</b></b></b></b></b></p><p><b class="b"><b class="a"><b class="a"><b class="a">two</b></b></b></b></p>"#,
        ),
        // Non-matching names with identical attributes do not count or get removed.
        (
            r#"<p><b class="a"><i class="a"><b class="a"><b class="a"><b class="a">one</p><p>two</p>"#,
            r#"<p><b class="a"><i class="a"><b class="a"><b class="a"><b class="a">one</b></b></b></i></b></p><p><i class="a"><b class="a"><b class="a"><b class="a">two</b></b></b></i></p>"#,
        ),
        // Entries before a marker are ignored and survive marker clearing.
        (
            r#"<p><b class="a"><b class="a"><object><b class="a"><b class="a"></object>one</p><p>two</p>"#,
            r#"<p><b class="a"><b class="a"><object><b class="a"><b class="a"></b></b></object>one</b></b></p><p><b class="a"><b class="a">two</b></b></p>"#,
        ),
    ];
    for (input, expected_body_inner) in cases {
        let dom = crate::DomHandle::new(input, "https://example.test/");
        let body = dom.query_selector("body").unwrap() as u32;
        assert_eq!(dom.inner_html(body), expected_body_inner, "{input}");
    }
}

#[test]
fn simd_from_utf8_lossy_replaces_invalid_bytes_in_every_stride_lane() {
    for lane in 0..4usize {
        let mut bytes = vec![b'a'; 64];
        bytes[lane * 16 + 7] = 0xFF;
        let text = crate::simd_from_utf8_lossy(&bytes);
        assert_eq!(
            text.chars().filter(|&c| c == '\u{FFFD}').count(),
            1,
            "lane {lane}: {text:?}"
        );
    }
    // Negative control: a valid 4-byte char at the same offsets survives unchanged.
    for lane in 0..4usize {
        let mut bytes = vec![b'a'; 64];
        let at = lane * 16 + 6;
        bytes[at..at + 4].copy_from_slice("😀".as_bytes());
        let expected = std::str::from_utf8(&bytes).expect("valid UTF-8");
        let text = crate::simd_from_utf8_lossy(&bytes);
        assert_eq!(text, expected, "lane {lane}");
    }
    // A char straddling the 64-byte stride stays whole through the continuation-byte extension.
    let mut straddling = vec![b'a'; 80];
    straddling[62..66].copy_from_slice("😀".as_bytes());
    let expected = std::str::from_utf8(&straddling).expect("valid UTF-8");
    let text = crate::simd_from_utf8_lossy(&straddling);
    assert_eq!(text, expected);
}

#[test]
fn simd_from_utf8_lossy_matches_std_across_stride_and_run_boundaries() {
    use std::borrow::Cow;
    fn check(bytes: &[u8]) {
        let text = crate::simd_from_utf8_lossy(bytes);
        let expected = String::from_utf8_lossy(bytes);
        assert_eq!(text, expected, "len {}: {bytes:?}", bytes.len());
        let valid = std::str::from_utf8(bytes).is_ok();
        assert_eq!(
            matches!(text, Cow::Borrowed(_)),
            valid,
            "borrowedness len {}: {bytes:?}",
            bytes.len()
        );
    }

    for len in [0usize, 1, 2, 3, 16, 63, 64, 65, 127, 128, 129, 192, 193] {
        let ascii = vec![b'a'; len];
        check(&ascii);
        for ch in ["é", "€", "😀"] {
            let raw = ch.as_bytes();
            if len < raw.len() {
                continue;
            }
            let mut bytes = ascii.clone();
            for at in [0, len - raw.len(), len / 2, 62, 63, 64] {
                if at + raw.len() <= len {
                    bytes[at..at + raw.len()].copy_from_slice(raw);
                    check(&bytes);
                    bytes[at..at + raw.len()].copy_from_slice(&ascii[at..at + raw.len()]);
                }
            }
        }
    }

    // Non-ASCII runs separated by all-ASCII strides, consecutive non-ASCII strides, and chars
    // ending at or crossing stride boundaries.
    for layout in [
        vec![(10, "é"), (80, "€")],
        vec![(10, "é"), (140, "😀")],
        vec![(60, "😀"), (128, "é")],
        vec![(63, "é"), (127, "€"), (190, "😀")],
        vec![(0, "😀"), (64, "😀"), (128, "😀"), (192, "😀")],
        vec![(61, "😀"), (129, "€")],
    ] {
        let mut bytes = vec![b'a'; 256];
        for (at, ch) in layout {
            let raw = ch.as_bytes();
            bytes[at..at + raw.len()].copy_from_slice(raw);
        }
        check(&bytes);
    }

    // Invalid sequences: stray continuations, truncated leads, overlongs, surrogates, and
    // out-of-range code points at stride edges, across runs, and in the tail.
    let invalid: &[&[u8]] = &[
        &[0x80],
        &[0xBF],
        &[0xC0, 0xAF],
        &[0xC3],
        &[0xE0, 0x80, 0xAF],
        &[0xED, 0xA0, 0x80],
        &[0xF0, 0x80, 0x80, 0xAF],
        &[0xF4, 0x90, 0x80, 0x80],
        &[0xF5],
        &[0xFF],
        &[0xE2, 0x82],
        &[0xF0, 0x9F, 0x98],
    ];
    for bad in invalid {
        for at in [0usize, 1, 62, 63, 64, 65, 126, 127, 128, 191, 192] {
            let mut bytes = vec![b'a'; 200];
            bytes[at..at + bad.len()].copy_from_slice(bad);
            check(&bytes);
            // Same invalid bytes after a non-ASCII run, so coalescing includes them.
            let mut run = vec![b'a'; 200];
            run[5..7].copy_from_slice("é".as_bytes());
            run[at..at + bad.len()].copy_from_slice(bad);
            check(&run);
        }
        let mut tail = vec![b'a'; 64];
        tail.extend_from_slice(bad);
        check(&tail);
    }

    // Deterministic byte soup over valid characters and invalid bytes around stride boundaries.
    let alphabet: &[&[u8]] = &[
        b"a",
        b" ",
        b"<",
        b"\x00",
        "é".as_bytes(),
        "€".as_bytes(),
        "😀".as_bytes(),
        &[0x80],
        &[0xC3],
        &[0xE2, 0x82],
        &[0xFF],
        &[0xF0, 0x9F],
    ];
    let mut state = 0x1234_5678u32;
    for len in [0usize, 1, 63, 64, 65, 127, 128, 129, 200] {
        for _ in 0..40 {
            let mut bytes = Vec::with_capacity(len + 4);
            while bytes.len() < len {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let piece = alphabet[(state as usize >> 8) % alphabet.len()];
                bytes.extend_from_slice(piece);
            }
            bytes.truncate(len);
            check(&bytes);
        }
    }
}

#[test]
fn doc_scanner_lossy_utf8_matches_scan_of_replacement_string() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"<!DOCTYPE html><html><head><title>");
    raw.extend(std::iter::repeat_n(b'a', 50));
    raw.extend_from_slice("é € 😀".as_bytes());
    raw.extend_from_slice(&[0xFF, 0xC3, b'a', 0x80]);
    raw.extend(std::iter::repeat_n(b'b', 60));
    raw.extend_from_slice("漢".as_bytes());
    raw.extend_from_slice(&[0xE2, 0x82]);
    raw.extend_from_slice(b"</title></head><body><script>var s = '");
    raw.extend(std::iter::repeat_n(b'x', 70));
    raw.extend_from_slice("😀".as_bytes());
    raw.extend_from_slice(&[0xF0, 0x9F, 0x98]);
    raw.extend_from_slice(b"';</script></body></html>");
    let mut scanner = crate::dom::scan::DocScanner::new();
    scanner.push(&raw);
    let got: Value = serde_json::from_str(&scanner.finish()).expect("scan JSON parses");
    let lossy = String::from_utf8_lossy(&raw);
    assert_eq!(got, scan_value(&lossy));
    assert!(got["title"]
        .as_str()
        .is_some_and(|t| t.contains('\u{FFFD}')));
}

/// Reattaches `finish_parts_raw` bodies onto the blanked scripts and serializes the result.
fn scan_json_with_reattached_bodies(html: &str) -> String {
    let mut scanner = crate::dom::scan::DocScanner::new();
    scanner.push(html.as_bytes());
    let (meta_json, bodies) = scanner.finish_parts_raw();
    let mut meta: Value = serde_json::from_str(&meta_json).expect("meta JSON parses");
    let scripts = meta["scripts"].as_array_mut().expect("scripts array");
    assert_eq!(scripts.len(), bodies.len(), "one body per script");
    for (script, body) in scripts.iter_mut().zip(bodies) {
        assert_eq!(script["body"], "", "inline bodies are blanked in meta JSON");
        script["body"] = Value::String(body);
    }
    serde_json::to_string(&meta).expect("reattached scan serializes")
}

#[test]
fn finish_parts_reattaches_bodies_into_the_whole_scan_json() {
    let html = concat!(
        "<!DOCTYPE html><html><head>",
        r#"<script type="importmap">{"imports":{"a":"./é.js"}}</script>"#,
        r#"<script>let q = '"' + '\\' + '😀'; // 漢字</script>"#,
        r#"<script>var s = "<\/script>";</script>"#,
        "<script></script>",
        r#"<script src="external.js"></script>"#,
        r#"<script src="other.js" defer>ignored inline text</script>"#,
        "<script>  \n\t </script>",
        "</head><body></body></html>",
    );
    let mut whole_scanner = crate::dom::scan::DocScanner::new();
    whole_scanner.push(html.as_bytes());
    let whole = whole_scanner.finish();
    let expected: Value = serde_json::from_str(&whole).expect("whole JSON parses");

    let scripts = expected["scripts"].as_array().expect("scripts array");
    assert!(
        scripts
            .iter()
            .any(|s| s["src"].is_null() && s["body"] != ""),
        "inline script bodies are present: {expected}"
    );
    assert!(
        scripts
            .iter()
            .any(|s| !s["src"].is_null() && s["body"] == ""),
        "external scripts keep an empty body: {expected}"
    );
    assert_eq!(
        expected["importMaps"][0]["body"], r#"{"imports":{"a":"./é.js"}}"#,
        "import map bodies stay in the meta JSON"
    );
    assert_eq!(
        scan_json_with_reattached_bodies(html),
        serde_json::to_string(&expected).expect("whole JSON serializes"),
        "reattached scan serializes identically"
    );
}

#[test]
fn multi_line_html_and_attribute_values_scan_identically_across_chunks() {
    let html = concat!(
        "<!DOCTYPE html>\n<html>\n<head>\n",
        "<title>Line one\nLine two &amp;\nLine three</title>\n",
        "<base href=\"/a/\n/b/\">\n",
        "<meta http-equiv=\"Content-Security-Policy\"\n",
        "      content=\"default-src 'self';\nscript-src 'self'\">\n",
        "<script\n  type=\"module\"\n  src=\"/app.js\"></script>\n",
        "<script>let a = 1;\nlet b = 2;</script>\n",
        "</head>\n<body\n  class=\"one\n  two\"\n  id=\"short\nvalue\">\n",
        "<iframe\n  src=\"/frame.html\"\n  name=\"f\n1\"></iframe>\n",
        "<link rel=\"modulepreload\"\n  href=\"/m.js\"\n  as=\"script\">\n",
        "<p>alpha\nbeta\n\r\ngamma</p>\n",
        "<span title=\"line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\">",
        "long</span>\n</body>\n</html>\n",
    );
    check(html);
    let whole = scan_value(html);
    for chunk_bytes in [1usize, 2, 7, 15, 16, 17, 31, 64, html.len()] {
        assert_eq!(
            scan_in_chunks(html, chunk_bytes),
            whole,
            "chunks of {chunk_bytes} bytes"
        );
    }
}

type TokenLog = Rc<RefCell<Vec<(String, u64)>>>;

fn record_token(tokens: &TokenLog, token: Token, line_number: u64) {
    tokens
        .borrow_mut()
        .push((format!("{token:?}"), line_number));
}

#[derive(Default)]
struct DefaultTrackingSink {
    tokens: TokenLog,
}

impl TokenSink for DefaultTrackingSink {
    type Handle = ();

    fn process_token(&self, token: Token, line_number: u64) -> TokenSinkResult<()> {
        record_token(&self.tokens, token, line_number);
        TokenSinkResult::Continue
    }
}

#[derive(Default)]
struct RecordingSink<const TRACK: bool> {
    tokens: TokenLog,
}

impl<const TRACK: bool> TokenSink for RecordingSink<TRACK> {
    type Handle = ();
    const TRACK_LINES: bool = TRACK;

    fn process_token(&self, token: Token, line_number: u64) -> TokenSinkResult<()> {
        record_token(&self.tokens, token, line_number);
        TokenSinkResult::Continue
    }
}

fn run_tokenizer<S: TokenSink<Handle = ()>>(sink: S, html: &str) {
    let opts = TokenizerOpts {
        exact_errors: false,
        discard_bom: true,
        ..Default::default()
    };
    let buffer = BufferQueue::default();
    buffer.push_back(StrTendril::from_slice(html));
    let tok = Tokenizer::new(sink, opts);
    let _ = tok.feed(&buffer);
    tok.end();
}

#[test]
fn tokenizer_line_tracking_default_and_disabled_parity() {
    let html = "<div\n  id=\"x\"\n  class=\"y\">\n<p>hello\nworld</p>\n</div>";
    let default_log = TokenLog::default();
    run_tokenizer(
        DefaultTrackingSink {
            tokens: Rc::clone(&default_log),
        },
        html,
    );
    let default_tokens = default_log.borrow().clone();
    let tag_lines: Vec<u64> = default_tokens
        .iter()
        .filter(|(token, _)| token.starts_with("TagToken("))
        .map(|(_, line)| *line)
        .collect();
    assert_eq!(tag_lines, vec![3, 4, 5, 6], "default sink tracks lines");

    let untracked_log = TokenLog::default();
    run_tokenizer(
        RecordingSink::<false> {
            tokens: Rc::clone(&untracked_log),
        },
        html,
    );
    let untracked_tokens = untracked_log.borrow().clone();
    let default_stream: Vec<&String> = default_tokens.iter().map(|(token, _)| token).collect();
    let untracked_stream: Vec<&String> = untracked_tokens.iter().map(|(token, _)| token).collect();
    assert_eq!(
        untracked_stream, default_stream,
        "TRACK_LINES=false keeps the token stream"
    );

    for html in [
        "<div\n  id=\"x\"\n  class=\"y\">hello</div>",
        "<p>a&amp;b\nc</p>",
    ] {
        let log = TokenLog::default();
        run_tokenizer(
            RecordingSink::<false> {
                tokens: Rc::clone(&log),
            },
            html,
        );
        let tokens = log.borrow();
        assert!(
            tokens.iter().all(|(_, line)| *line == 1),
            "TRACK_LINES=false skips line updates for {html:?}: {tokens:?}"
        );
    }
}

struct TextSliceLog {
    slices: Rc<RefCell<Vec<(String, bool)>>>,
}

impl TokenSink for TextSliceLog {
    type Handle = ();

    fn process_token(&self, _token: Token, _line_number: u64) -> TokenSinkResult<()> {
        TokenSinkResult::Continue
    }

    fn process_text_slice(&self, text: &str, _line_number: u64, known_ascii: bool) {
        self.slices
            .borrow_mut()
            .push((text.to_string(), known_ascii));
    }
}

fn tokenizer_text_slices(html: &str) -> Vec<(String, bool)> {
    let slices = Rc::new(RefCell::new(Vec::new()));
    run_tokenizer(
        TextSliceLog {
            slices: Rc::clone(&slices),
        },
        html,
    );
    let out = slices.borrow().clone();
    out
}

#[test]
fn fast_entity_text_slices_carry_ascii_and_negative_controls() {
    let cases = [
        ("&amp;", "&", true),
        ("&amp;x", "&x", true),
        ("&amp;漢", "&漢", false),
        ("&nbsp;", "\u{00A0}", false),
        ("&#x6F22;", "漢", false),
        ("a&amp;b", "a&b", true),
        ("a&nbsp;b", "a\u{00A0}b", false),
        ("a&#x6F22;b", "a漢b", false),
        ("é&amp;b", "é&b", false),
    ];
    for (html, expected, ascii) in cases {
        let slices = tokenizer_text_slices(html);
        assert!(
            slices
                .iter()
                .any(|(text, known)| text == expected && *known == ascii),
            "{html:?}: {slices:?}"
        );
    }

    for html in [
        "<style>&amp;/* monospace */</style>",
        "<style>/* &amp; DM Mono */</style>",
        "<p>&amp;漢</p><style>font-family:monospace</style>",
    ] {
        check(html);
        let whole = scan_value(html);
        assert_eq!(whole["source"]["fonts"]["mono"], true, "{html}");
        assert_eq!(scan_in_chunks(html, 3), whole, "{html}");
    }
}

#[test]
fn mixed_case_duplicate_attributes_keep_first_occurrence() {
    for html in [
        "<div class=\"x\" CLASS=\"font-mono\">hi</div>",
        "<div title=\"x\" TITLE=\"漢\">hi</div>",
        "<div lang=\"en\" LANG=\"ja\">hi</div>",
    ] {
        check(html);
        let whole = scan_value(html);
        assert_eq!(whole["source"]["fonts"]["mono"], false, "{html}");
        assert_eq!(whole["source"]["fonts"]["cjk"], false, "{html}");
        assert_eq!(whole["source"]["fonts"]["cjkRegions"], json!([]), "{html}");
        for chunk in [1usize, 3, 16] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }

    let distinct = "<div id=\"a\" class=\"font-mono\" title=\"x\">hi</div>";
    check(distinct);
    assert_eq!(
        scan_value(distinct)["source"]["fonts"]["mono"],
        true,
        "distinct lowercase attributes still scan all metadata"
    );
}

#[test]
fn fast_data_scan_stop_bytes_preserve_entity_and_chunk_semantics() {
    for html in [
        "<p>abc&amp;def</p>",
        "<p>abc&amp;def&lt;ghi</p>",
        "<p>abc&amp;def&gt;ghi</p>",
        "<p>abc&amp;def\nghi</p>",
        "<p>abc&amp;def\0ghi</p>",
        "<p>abc&amp;def\rghi</p>",
        "<p>&amp;&lt;&gt;&#x6F22;&nbsp;</p>",
        "<p>a&amp;b&amp;c</p>",
        "<p>&lt no; &nope; &gt; &amp</p>",
    ] {
        check(html);
        let whole = scan_value(html);
        for chunk in [1usize, 2, 3, 5, 7, 16, 17, 64] {
            assert_eq!(scan_in_chunks(html, chunk), whole, "{html} chunk={chunk}");
        }
    }
}

#[test]
fn fast_start_tags_preserve_raw_state_end_tag_matching_across_chunks() {
    let html = concat!(
        "<div><p>fast</p></div>",
        "<title>RCDATA &amp; text</title>",
        "<style>p{color:red}</style>",
        "<textarea>RCDATA &lt;x&gt;</textarea>",
        "<script>var a = 1 < 2;</script>",
        "<script>let s = '</scr' + 'ipt>';</script>",
        "<svg><script>svg()</script></svg>",
        "<script>after()</script>",
    );
    check(html);
    let whole = scan_value(html);
    assert_eq!(whole["title"], "RCDATA & text");
    let scripts = whole["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 4);
    assert!(scripts.iter().any(|s| s["body"] == "svg()"));
    assert!(scripts.iter().any(|s| s["body"] == "after()"));
    for chunk in [1usize, 2, 3, 5, 7, 16, 17, 31, 64, html.len()] {
        assert_eq!(scan_in_chunks(html, chunk), whole, "chunk={chunk}");
    }

    for html in [
        "<div><p>a</p></div><TITLE>x</TITLE><SCRIPT>one()</SCRIPT>",
        "<div><STYLE>p{}</STYLE><SCRIPT>two()</SCRIPT>",
        "<p>x</p><TEXTAREA>&amp;</TEXTAREA><SCRIPT>three()</SCRIPT>",
        "<div><p>x</p></div><title>a</style>b</title><script>c</script>",
        "<div><p>x</p></div><style>a</title>b</style><script>d</script>",
    ] {
        check(html);
        let whole = scan_value(html);
        assert_eq!(scan_in_chunks(html, 1), whole, "{html} chunk=1");
        assert_eq!(scan_in_chunks(html, 7), whole, "{html} chunk=7");
    }
}

#[test]
fn script_named_refs_trigger_parsed_text_probe() {
    let uncommon = scan_value("<script>el.innerHTML = '&rarr;';</script>");
    assert_eq!(uncommon["source"]["fonts"]["namedRefs"], true);
    let plain = scan_value("<script>el.innerHTML = '&amp;';</script>");
    assert_eq!(plain["source"]["fonts"]["namedRefs"], false);
}

#[test]
fn iframes_inside_svg_integration_points_are_scanned() {
    let html = "<svg><foreignObject><iframe src='inside.html'></iframe></foreignObject></svg><iframe src='after.html'></iframe>";
    let value = scan_value(html);
    let iframes = value["iframes"].as_array().unwrap();
    assert_eq!(iframes.len(), 2, "{iframes:?}");
    assert_eq!(iframes[0]["src"], "inside.html");
    assert_eq!(iframes[1]["src"], "after.html");
}

#[test]
fn mathml_annotation_xml_integration_and_svg_transition() {
    let html = concat!(
        "<script>window.ran = false</script>",
        "<math><annotation-xml encoding=\"image/svg+xml\"><svg>",
        "<foreignObject><div></div></foreignObject><style/>",
        "</svg></annotation-xml></math>",
        "<script>window.ran = true</script>",
        "<iframe src=\"/child\"></iframe>",
    );
    check(html);
    let value = scan_value(html);
    let scripts = value["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 2, "{value}");
    assert_eq!(scripts[0]["body"], "window.ran = false");
    assert_eq!(scripts[1]["body"], "window.ran = true");
    let iframes = value["iframes"].as_array().unwrap();
    assert_eq!(iframes.len(), 1, "{value}");
    assert_eq!(iframes[0]["src"], "/child");
    for chunk in [1usize, 7, 64] {
        assert_eq!(scan_in_chunks(html, chunk), value, "chunk={chunk}");
    }
}

#[test]
fn arbitrary_foreign_ancestor_closes_integration_point() {
    let html = concat!(
        "<script>window.ran = false</script>",
        "<svg><g><title>Icon</g><style/></svg>",
        "<script>window.ran = true</script>",
    );
    check(html);
    let value = scan_value(html);
    let scripts = value["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 2, "{value}");
    assert_eq!(scripts[0]["body"], "window.ran = false");
    assert_eq!(scripts[1]["body"], "window.ran = true");
    for chunk in [1usize, 7, 64] {
        assert_eq!(scan_in_chunks(html, chunk), value, "chunk={chunk}");
    }
}

#[test]
fn xhtml_script_in_foreign_object_keeps_cdata_script_text() {
    let html = concat!(
        "<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>t</title></head>",
        "<body><svg><foreignObject><div><script><![CDATA[\n",
        "window.result = 1; // </script>\n",
        "window.result = 2;\n",
        "]]></script></div></foreignObject></svg></body></html>",
    );
    check(html);
    let value = scan_value(html);
    let scripts = value["scripts"].as_array().unwrap();
    assert_eq!(scripts.len(), 1, "{value}");
    let body = scripts[0]["body"].as_str().unwrap();
    assert!(body.contains("window.result = 1;"), "{body:?}");
    assert!(body.contains("window.result = 2;"), "{body:?}");
    for chunk in [1usize, 7, 64] {
        assert_eq!(scan_in_chunks(html, chunk), value, "chunk={chunk}");
    }
}

#[test]
fn script_body_mono_font_hint() {
    let mono =
        "<script>out.innerHTML = '<span style=\"font-family:monospace\">iiiiWWWW</span>'</script>";
    assert_eq!(scan_value(mono)["source"]["fonts"]["mono"], true);
    for chunk in [1usize, 7, 64] {
        assert_eq!(scan_in_chunks(mono, chunk)["source"]["fonts"]["mono"], true);
    }
    let plain =
        "<script>out.innerHTML = '<span style=\"font-family:sans-serif\">iiiiWWWW</span>'</script>";
    assert_eq!(scan_value(plain)["source"]["fonts"]["mono"], false);
}
