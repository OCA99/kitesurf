// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { describe, expect, it } from "vitest";
import { sourceDoctypeOf } from "../../page-script/src/source-scan.ts";

describe("sourceDoctypeOf", () => {
  it.each([
    [
      "<!doctype html><p>",
      {
        markup: "<!DOCTYPE html>",
        end: 15,
        name: "html",
        publicId: "",
        systemId: "",
      },
    ],
    [
      " \n<!-- a --><!----><!DOCTYPE html>",
      {
        markup: "<!DOCTYPE html>",
        end: 34,
        name: "html",
        publicId: "",
        systemId: "",
      },
    ],
    [
      '  <!-- a -->\n<!DOCTYPE html PUBLIC "x">',
      {
        markup: '<!DOCTYPE html PUBLIC "x">',
        end: 39,
        name: "html",
        publicId: "x",
        systemId: "",
      },
    ],
    [
      '<!DOCTYPE html SYSTEM "about:legacy-compat">',
      {
        markup: '<!DOCTYPE html SYSTEM "about:legacy-compat">',
        end: 44,
        name: "html",
        publicId: "",
        systemId: "about:legacy-compat",
      },
    ],
    [
      '<!DOCTYPE HTML PUBLIC "Pub" "Sys"><p>',
      {
        markup: '<!DOCTYPE html PUBLIC "Pub" "Sys">',
        end: 34,
        name: "HTML",
        publicId: "Pub",
        systemId: "Sys",
      },
    ],
    [
      '<!DOCTYPE html PUBLIC"id" "sys">',
      {
        markup: '<!DOCTYPE html PUBLIC "id" "sys">',
        end: 32,
        name: "html",
        publicId: "id",
        systemId: "sys",
      },
    ],
    [
      '<!DOCTYPE html PUBLIC"id""sys">',
      {
        markup: '<!DOCTYPE html PUBLIC "id" "sys">',
        end: 31,
        name: "html",
        publicId: "id",
        systemId: "sys",
      },
    ],
    [
      '<?xml version="1.0"?><!DOCTYPE HTML><p>',
      {
        markup: "<!DOCTYPE html>",
        end: 36,
        name: "HTML",
        publicId: "",
        systemId: "",
      },
    ],
  ])("finds the doctype in %j", (html, expected) => {
    expect(sourceDoctypeOf(html)).toEqual(expected);
  });

  it.each([
    ["x<!doctype html>"],
    ["<!-- a --> b --><!doctype html>"],
    ["<!-- open"],
    ["<html>"],
    ["<!doctypes>"],
    ["\u0085<!doctype html>"],
    ['<?xml version="1.0"<!doctype html>'],
  ])("finds no doctype in %j", (html) => {
    expect(sourceDoctypeOf(html)).toBeNull();
  });

  it("keeps a raw markup that does not parse as a PUBLIC doctype", () => {
    expect(sourceDoctypeOf('<!doctype html\u0085PUBLIC "x">')).toEqual({
      markup: '<!doctype html\u0085PUBLIC "x">',
      end: 26,
      name: "html\u0085PUBLIC",
      publicId: "",
      systemId: "",
    });
  });

  // A backtracking pattern takes about a second on this input and doubles with every two more
  // comments, so it fails here instead of hanging the run.
  it("scans empty comments without a doctype in linear time", () => {
    const html = "<!--" + "--><!--".repeat(28) + "x";
    const started = performance.now();
    expect(sourceDoctypeOf(html)).toBeNull();
    expect(performance.now() - started).toBeLessThan(50);
  });

  // The engine runs this before the navigate RPC, so a long prolog must stay linear too.
  it.each([
    ["a long comment prolog", "<!-- build step -->\n".repeat(20_000) + "<html>"],
    ["a long declaration prolog", "<?xml version='1.0'?>".repeat(20_000) + "<html>"],
    [
      "long whitespace before many candidates",
      " ".repeat(16_000) + "x" + "<!doctype>".repeat(16_000),
    ],
  ])("scans %s in linear time", (_label, html) => {
    const started = performance.now();
    expect(sourceDoctypeOf(html)).toBeNull();
    expect(performance.now() - started).toBeLessThan(250);
  });
});
