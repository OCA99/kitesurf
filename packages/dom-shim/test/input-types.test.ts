// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { describe, expect, it } from "vitest";
import { sanitizeValue } from "../src/input-types.js";

// Cases from WPT html/semantics/forms/the-input-element/datetime-local.html.
describe("datetime-local value sanitization", () => {
  it.each([
    ["2014-01-01T11:11:11.111", "2014-01-01T11:11:11.111"],
    ["2014-01-01 11:11:11.111", "2014-01-01T11:11:11.111"],
    ["2014-01-01 11:11", "2014-01-01T11:11"],
    ["2014-01-01 00:00:00.000", "2014-01-01T00:00"],
    ["2014-01-01T11:11:00", "2014-01-01T11:11"],
    ["2000-01-01T12:30:00.5", "2000-01-01T12:30:00.5"],
    ["2000-01-01T12:30:00.040", "2000-01-01T12:30:00.04"],
    ["2000-01-01T12:30:00.003", "2000-01-01T12:30:00.003"],
  ])("normalizes %j to %j", (value, expected) => {
    expect(sanitizeValue("datetime-local", value)).toBe(expected);
  });

  it.each([
    "2014-01-0 11:11",
    "2014-01-01 11:1",
    "2014-01-01H11:11",
    "2014-01-01 11:11:12.1234",
    "300000-01-01T00:00",
  ])("empties the invalid value %j", (value) => {
    expect(sanitizeValue("datetime-local", value)).toBe("");
  });
});
