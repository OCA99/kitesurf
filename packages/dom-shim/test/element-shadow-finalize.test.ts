// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, it } from "vitest";
import { Element } from "../src/element/index.js";
import { buildDocument } from "../src/index.js";

it("finalizes the shadow DOM members shadow.ts installs on Element.prototype", () => {
  // oxlint-disable-next-line kitesurf/no-chained-type-assertions -- minimal DomHandle fixture.
  const dom = {
    documentNodeId: () => 0,
    startupScan: () => ({ namedIds: [], shadowTemplates: [] }),
  } as unknown as Parameters<typeof buildDocument>[0];
  buildDocument(dom, { pageUrl: "https://example.test/", initialCookieString: "" });

  const shadowRoot = Object.getOwnPropertyDescriptor(Element.prototype, "shadowRoot");
  expect(shadowRoot?.get?.name).toBe("get shadowRoot");
  expect(() => shadowRoot?.get?.call({})).toThrow(TypeError);
  expect(Element.prototype.attachShadow.name).toBe("attachShadow");
  expect(Element.prototype.getHTML.name).toBe("getHTML");
  expect(Element.prototype.setHTMLUnsafe.name).toBe("setHTMLUnsafe");
  const attachShadow = Element.prototype.attachShadow as (this: unknown, init: unknown) => unknown;
  expect(() => attachShadow.call({}, { mode: "open" })).toThrow(TypeError);
});
