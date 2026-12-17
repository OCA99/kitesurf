// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

test("Boa resumes a numeric loop without replaying a write before coercion", async ({ page }) => {
  await setContent(page, "<title>loop</title>");
  const result = await page.evaluate(() => {
    const input = Array.from({ length: 200 }, (_, i) => i);
    const writes = new Array<number>(200).fill(0);
    let calls = 0;
    Reflect.set(input, 117, {
      valueOf() {
        ++calls;
        throw 9;
      },
    });
    let i = 0;
    let sum = 0;
    try {
      for (; i < 200; ++i) {
        writes[i] = writes[i]! + 1;
        sum += input[i]!;
      }
    } catch (error) {
      return [error, calls, i, sum, ...writes.slice(116, 119)];
    }
    return [];
  });
  expect(result).toEqual([9, 1, 117, (117 * 116) / 2, 1, 1, 0]);
});

test("Boa keeps the exception handler across long dispatch runs", async ({ page }) => {
  await setContent(page, "<title>dispatch</title>");
  const result = await page.evaluate(() => {
    function step(i: number) {
      if (i === 9000) throw i;
      return i + 1;
    }
    let sum = 0;
    let cleanups = 0;
    let caught;
    try {
      for (let i = 0; i < 10000; ++i) sum += step(i);
    } catch (error) {
      caught = error;
    } finally {
      ++cleanups;
    }
    return [sum, caught, cleanups];
  });
  expect(result).toEqual([(9000 * 9001) / 2, 9000, 1]);
});

test("Boa stops string and comment scans at every SIMD lane", async ({ page }) => {
  await setContent(page, "<title>lexer</title>");
  const lines = [];
  const expected = [];
  // Generate the source outside the page so the Wasm lexer, not the test transpiler,
  // sees the exact byte before each delimiter, escape and non-ASCII character.
  for (let length = 0; length <= 97; ++length) {
    const prefix = "x".repeat(length);
    for (const quote of ["'", '"']) {
      lines.push(
        `out.push(${quote}${prefix}${quote}, ${quote}${prefix}\\n漢${quote}, ${quote}${prefix}é${quote});`,
      );
      expected.push(prefix, prefix + "\n漢", prefix + "é");
    }
    for (const stop of ["\n", "\r", "\u2028", "\u2029"]) {
      lines.push(`//${prefix}${stop}out.push(${length});`);
      expected.push(length);
    }
    lines.push(`/*${prefix}*/out.push(${length});`);
    expected.push(length);
  }
  const source = `(() => { const out = [];\n${lines.join("\n")}\nreturn out; })()`;
  expect(await page.evaluate(source)).toEqual(expected);
});
