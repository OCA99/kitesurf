// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

import { expect, test } from "./harness";
import { setContent } from "./set-content";

// XHR "new FormData(form, submitter)": a submitter that is not a submit button throws TypeError,
// and one another form owns throws a "NotFoundError" DOMException (WPT constructor-submitter).
test("new FormData rejects a bad submitter with the standard errors", async ({ page }) => {
  await setContent(
    page,
    `<!doctype html><form id=f><input name=n1 value=v1><button id=b>go</button></form>
    <form id=other><button id=other-button>x</button></form>`,
  );
  const errors = await page.evaluate(() => {
    const form = document.getElementById("f") as HTMLFormElement;
    const describe = (fn: () => unknown) => {
      try {
        fn();
        return "no error";
      } catch (e) {
        const error = e as Error;
        return `${error.constructor === TypeError ? "TypeError" : error.constructor.name}:${error.name}`;
      }
    };
    return {
      notSubmitButton: describe(
        () => new FormData(form, form.querySelector("[name=n1]") as HTMLElement),
      ),
      otherForm: describe(() => new FormData(form, document.getElementById("other-button"))),
      notForm: describe(() => Reflect.construct(FormData, [document.body])),
      ok: describe(() => new FormData(form, document.getElementById("b"))),
    };
  });
  expect(errors).toEqual({
    notSubmitButton: "TypeError:TypeError",
    otherForm: "DOMException:NotFoundError",
    notForm: "TypeError:TypeError",
    ok: "no error",
  });
}, 60_000);
