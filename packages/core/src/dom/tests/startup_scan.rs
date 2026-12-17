// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Single-pass startup scan parity against `querySelectorAll` and `<template>` inertness.

use crate::DomHandle;

#[test]
fn startup_scan_collects_all_buckets_and_skips_inert_templates() {
    let html = r##"<!DOCTYPE html>
<html>
<head>
  <link rel="PRELOAD" as="style" href="/a.css">
  <link rel="icon" href="/b.ico">
  <link rel="modulepreload" href="/c.js">
  <link rel="alternate preload" as="style" href="/d.css">
  <script src="/s1.js"></script>
</head>
<body>
  <div id="hero"><span id="hero"></span><i id="0num"></i><i id="_priv"></i><i id="$dlr"></i><b id="hyphen-id"></b><u id="foo_1$x"></u><em id=""></em></div>
  <div id="host"><template id="tplSelf" shadowrootmode="open"><span id="insideShadowTpl"></span><script src="/inside-tpl.js"></script><iframe srcdoc=""></iframe></template></div>
  <template><div id="insideInertTpl"><svg><use href="#x"></use></svg><link rel="preload" as="style" href="/inert.css"></div><span><template id="nestedShadowTpl" shadowrootmode="open"><script src="/nested-tpl.js"></script></template></span></template>
  <svg><g><use href="/sprite.svg#a"></use></g></svg>
  <use href="#outside-svg"></use>
  <iframe srcdoc=""></iframe>
  <script>1</script>
</body>
</html>"##;
    let dom = DomHandle::new(html, "https://test.example/");
    let scan = dom.collect_startup_scan();

    let ids: Vec<&str> = scan.named_ids.split('\0').collect();
    assert_eq!(
        ids,
        vec![
            "hero",
            "0num",
            "_priv",
            "$dlr",
            "hyphen-id",
            "foo_1$x",
            "host",
            "tplSelf"
        ]
    );

    let to_u32 = |sel: &str| -> Vec<u32> {
        dom.query_selector_all(sel)
            .expect("selector ok")
            .into_iter()
            .map(|id| id as u32)
            .collect()
    };
    assert_eq!(scan.shadow_templates, to_u32("template[shadowrootmode]"));
    assert_eq!(scan.svg_uses.len(), 1);
    assert_eq!(scan.preload_links.len(), 2);
    assert_eq!(scan.iframes.len(), 1);
    assert_eq!(scan.scripts.len(), 2);
}
