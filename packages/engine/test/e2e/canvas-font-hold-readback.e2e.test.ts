// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

test("synchronous canvas readback flushes preceding draws during a pending font upgrade", async ({
  page,
}) => {
  await setContent(
    page,
    `<p>漢字</p><svg width="60" height="20"><text y="15">✓</text></svg>
     <script>
       const canvas = document.createElement("canvas");
       canvas.width = 40;
       canvas.height = 40;
       document.body.appendChild(canvas);
       const ctx = canvas.getContext("2d");
       ctx.fillRect(0, 0, 10, 10);
       ctx.fillText("A", 20, 20);
       globalThis.__readback = Array.from(ctx.getImageData(0, 0, 1, 1).data);
     </script>`,
  );
  expect(await page.evaluate(() => Reflect.get(globalThis, "__readback"))).toEqual([0, 0, 0, 255]);
});
