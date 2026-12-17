// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { describe, expect, it } from "vitest";
import { scanSourceFonts } from "../../page-script/src/source-scan.ts";

describe("scanSourceFonts outline scoping", () => {
  it("keeps full outlines (including non-Latin) for a real <canvas> element", () => {
    const scan = scanSourceFonts("<canvas width=100 height=100></canvas><p>漢字 한글 →</p>");
    expect(scan.outline).toBe(true);
    expect(scan.outlineNonLatin).toBe(true);
    expect(scan.cjk).toBe(true);
    expect(scan.scripts).toContain("Hang");
  });

  it("ignores <canvas> mentions inside quoted HTML attributes, comments, and scripts", () => {
    const attr = scanSourceFonts(
      '<a title="Use the HTML <img> or <canvas> element">canvas</a><p>漢字 한글 →</p>',
    );
    expect(attr.outline).toBe(false);
    expect(attr.outlineNonLatin).toBe(false);
    expect(attr.cjk).toBe(true);

    const commented = scanSourceFonts("<!-- <canvas></canvas> --><p>漢字</p>");
    expect(commented.outline).toBe(false);
    expect(commented.outlineNonLatin).toBe(false);

    const scripted = scanSourceFonts('<script>const s = "<canvas></canvas>";</script><p>漢字</p>');
    expect(scripted.outline).toBe(false);
    expect(scripted.outlineNonLatin).toBe(false);
  });

  it("handles repeated unclosed <svg tokens and large Latin SVG pages", () => {
    const unclosed = scanSourceFonts("<text>" + "<svg ".repeat(40_000) + ">");
    expect(unclosed.outline).toBe(false);
    expect(unclosed.outlineNonLatin).toBe(false);

    const manySvgs = scanSourceFonts(
      "<p>&amp;</p>" + "<svg><text>hello</text></svg>".repeat(120_000),
    );
    expect(manySvgs.outline).toBe(true);
    expect(manySvgs.outlineNonLatin).toBe(false);
  });

  it("keeps non-Latin faces lazy when static <svg><text> is purely Latin", () => {
    const html =
      "<p>漢字 한글 العربية ∑</p>" +
      '<svg viewBox="0 0 100 20"><text x="0" y="15">Hello 10\u2009px — €5</text></svg>' +
      '<svg viewBox="0 0 100 20"><foreignObject><a href="#x">fetch graph</a></foreignObject></svg>';
    const scan = scanSourceFonts(html);
    expect(scan.outline).toBe(true);
    expect(scan.outlineNonLatin).toBe(false);
    expect(scan.cjk).toBe(true);
  });

  it.each([
    ["CJK in SVG", "<svg><text>漢字</text></svg>"],
    ["CJK punctuation in SVG", "<svg><text>「テスト」</text></svg>"],
    ["Katakana extension in SVG", "<svg><text>\u31F0</text></svg>"],
    ["Hangul in SVG", "<svg><text>한글</text></svg>"],
    ["symbol in SVG", "<svg><text>→</text></svg>"],
    ["numeric char ref in SVG", "<svg><text>&#x6F22;</text></svg>"],
    ["uncommon named ref in SVG", "<svg><text>&rarr;</text></svg>"],
    ["quoted /> in svg open tag", '<svg data-x="a/>b"><text>漢</text></svg>'],
    ["unquoted / in svg attr", "<svg width=100%/><text>漢</text></svg>"],
    ["quoted </svg> inside svg", '<svg><rect data-x="</svg>"/><text>漢</text></svg>'],
    ["commented </svg>", "<svg><!-- </svg> --><text>漢</text></svg>"],
    ["bang-commented </svg>", "<svg><!-- </svg> --!><text>漢</text></svg>"],
    ["bogus-comment </svg>", "<svg><! </svg> --><text>漢</text></svg>"],
    ["processing-instruction </svg>", "<svg><?pi </svg> ?><text>漢</text></svg>"],
    ["slash-space in svg open tag", "<svg/ ><text>漢</text></svg>"],
    ["CDATA </svg>", "<svg><![CDATA[</svg>]]><text>漢</text></svg>"],
    ["unquoted quote before canvas", '<div data=a"b><canvas></canvas></div>'],
    [
      "<foreignObject>",
      "<svg><foreignObject><textarea></svg></textarea></foreignObject><text>漢</text></svg>",
    ],
    ["<iframe srcdoc>", '<iframe srcdoc="<svg><text>Hello</text></svg>"></iframe>'],
    [
      "self-closing XHTML script before canvas",
      '<?xml version="1.0"?><html xmlns="http://www.w3.org/1999/xhtml"><script src="a.js"/><canvas></canvas></html>',
    ],
  ])("requests full non-Latin outlines for %s", (_label, html) => {
    const scan = scanSourceFonts(html);
    expect(scan.outline).toBe(true);
    expect(scan.outlineNonLatin).toBe(true);
  });

  it.each([
    ["<text> outside <svg>", "<svg><rect/></svg><text>outside</text>"],
    ["quoted </x><canvas>", '<div title="</x><canvas>">t</div>'],
    ["quoted > before <canvas>", '<div title="a>b<canvas>">t</div>'],
    ["unquoted quote hiding > before canvas", '<div a=x"y b="><canvas>">t</div>'],
    [
      "escaped <iframe srcdoc>",
      "<pre>&lt;iframe srcdoc=&quot;&lt;svg&gt;&lt;/svg&gt;&quot;&gt;</pre><p>漢字</p>",
    ],
    ["data-srcdoc attribute on iframe", '<iframe data-srcdoc="x"></iframe><p>漢</p>'],
    ["commented <iframe srcdoc>", '<!-- <iframe srcdoc="x"> --><p>漢</p>'],
  ])("keeps outlines off for %s", (_label, html) => {
    const scan = scanSourceFonts(html);
    expect(scan.outline).toBe(false);
    expect(scan.outlineNonLatin).toBe(false);
  });

  it("scopes outlineGroups to only the non-Latin groups used in static <svg><text>", () => {
    const symbolSvg = scanSourceFonts(
      "<p>漢字 ∑ العربية</p><svg><text>Warning \u26A0\uFE0F — café</text></svg>",
    );
    expect(symbolSvg.outline).toBe(true);
    expect(symbolSvg.outlineNonLatin).toBe(true);
    expect(symbolSvg.outlineGroups).toEqual({
      symbols: true,
      symbols2: true,
      math: false,
      cjk: false,
      cjkRegions: [],
      scripts: [],
    });

    const katakanaExt = scanSourceFonts("<p>漢字</p><svg><text>\u31F0</text></svg>");
    expect(katakanaExt.outlineGroups?.cjkRegions).toEqual(["JP"]);

    // Unclassified or cross-face-overlapping codepoints fail safe to full mode.
    for (const ch of ["\u{1D434}", "\u2501", "\u2102", "\u{1F100}"]) {
      const fallback = scanSourceFonts(`<p>漢字</p><svg><text>${ch}</text></svg>`);
      expect(fallback.outline).toBe(true);
      expect(fallback.outlineNonLatin).toBe(true);
      expect(fallback.outlineGroups).toBeUndefined();
    }

    // Unterminated `<svg` start tag with no `<text>` anywhere does not force full outlines.
    const truncated = scanSourceFonts("<p>漢字</p><svg width=100");
    expect(truncated.outline).toBe(false);
    expect(truncated.outlineNonLatin).toBe(false);
  });

  it("falls back to full outlines when static SVG text names a font explicitly", () => {
    const explicit = scanSourceFonts(
      '<p>漢字</p><svg width="100" height="50"><text y="35" font-size="32" font-family="Noto Sans CJK SC">✓</text></svg>',
    );
    expect(explicit.outline).toBe(true);
    expect(explicit.outlineNonLatin).toBe(true);
    expect(explicit.outlineGroups).toBeUndefined();

    const styled = scanSourceFonts(
      "<p>漢字</p><svg><style>text { font: 12px sans-serif; }</style><text>✓</text></svg>",
    );
    expect(styled.outline).toBe(true);
    expect(styled.outlineNonLatin).toBe(true);
    expect(styled.outlineGroups).toBeUndefined();

    // Negative control: font-size does not name a font, so the scoped groups still apply.
    const sizeOnly = scanSourceFonts('<p>漢字</p><svg><text font-size="32">✓</text></svg>');
    expect(sizeOnly.outlineGroups).toBeDefined();
  });
});
