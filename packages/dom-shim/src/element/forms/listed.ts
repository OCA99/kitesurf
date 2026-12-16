// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Resolves form owners and collects the controls listed by a form.

import type * as Idl from "../../idl/types.generated.js";
import { DOCUMENT_POSITION_FOLLOWING, DOCUMENT_POSITION_PRECEDING } from "../../constants.js";
import { formBehindProxy } from "../../registries.js";
import { ksInternals } from "../../internals.js";
import { htmlTagOf, isHtmlTag } from "../html-tag.js";
import type { Element } from "../element.js";
import type { HTMLFormElement } from "./form.js";
import type { HTMLButtonElement } from "./button.js";
import type { HTMLFieldSetElement, HTMLLegendElement } from "./fieldset.js";
import type { HTMLInputElement } from "./input.js";
import type { HTMLObjectElement } from "../embedded.js";
import type { HTMLOutputElement } from "./output.js";
import type { HTMLSelectElement } from "./select.js";
import type { HTMLTextAreaElement } from "./textarea.js";

interface IdLookupTree {
  getElementById(id: string): Element | null;
}

// A document, detached document or shadow root keeps an ID map over its own tree.
function isIdLookupTree(root: object): root is IdLookupTree {
  return typeof Reflect.get(root, "getElementById") === "function";
}

// https://html.spec.whatwg.org/#reset-the-form-owner
function resolveFormOwner(control: Element): HTMLFormElement | null {
  const ref = control.getAttribute("form");
  if (ref !== null) {
    // A present form attribute decides the owner outright: an empty or unmatched
    // value never falls back to an ancestor form.
    if (ref === "" || !control.isConnected) return null;
    // The ID names an element in the control's own tree, so a control in a shadow
    // root or a detached tree never resolves a form in the document.
    const root = control.getRootNode();
    if (!isIdLookupTree(root)) return null;
    const owner = root.getElementById(ref);
    return isHtmlTag(owner, "form") ? owner : null;
  }
  let n = control.parentNode;
  while (n) {
    if (isHtmlTag(n, "form")) return n;
    n = n.parentNode;
  }
  return null;
}

type ListedElement =
  | HTMLButtonElement
  | HTMLFieldSetElement
  | HTMLInputElement
  | HTMLObjectElement
  | HTMLOutputElement
  | HTMLSelectElement
  | HTMLTextAreaElement;
// https://html.spec.whatwg.org/#category-listed
const LISTED_TAGS = new Set([
  "button",
  "fieldset",
  "input",
  "object",
  "output",
  "select",
  "textarea",
]);
function isFormListed(el: unknown): el is ListedElement {
  const tag = htmlTagOf(el);
  return tag !== null && LISTED_TAGS.has(tag);
}

function isInsideExemptLegend(control: Element, disabledFieldset: HTMLFieldSetElement): boolean {
  let firstLegend: HTMLLegendElement | null = null;
  const kids = disabledFieldset.children;
  if (kids) {
    for (let i = 0; i < kids.length; i++) {
      const child = kids[i];
      if (isHtmlTag(child, "legend")) {
        firstLegend = child;
        break;
      }
    }
  }
  if (!firstLegend) return false;
  let p = control.parentNode;
  while (p && p !== disabledFieldset) {
    if (p === firstLegend) return true;
    p = p.parentNode;
  }
  return false;
}
function isDisabledInFormContext(input: object): boolean {
  // Shared callers pass DOM wrappers through a structural AgentControl contract.
  const control = input as Element;
  if (control.disabled) return true;
  let p = control.parentNode;
  while (p) {
    if (isHtmlTag(p, "fieldset") && p.disabled) {
      if (!isInsideExemptLegend(control, p)) return true;
    }
    p = p.parentNode;
  }
  return false;
}

// PageScript's CDP click and implicit submission share this check, legend exemption included.
ksInternals.isDisabledInFormContext = isDisabledInFormContext;

// A submit or reset button's activation behavior.
// https://html.spec.whatwg.org/#the-button-element
function activateFormButton(
  control: HTMLButtonElement | HTMLInputElement,
  kind: "submit" | "reset",
): void {
  // A disabled fieldset ancestor disables the button too, outside its first legend.
  if (isDisabledInFormContext(control)) return;
  const form = control.form;
  if (!form) return;
  if (kind === "submit") {
    // HTML §4.10.21.3 step 1: a disconnected form does not submit.
    if (!form.isConnected) return;
    try {
      form.__ksRequestSubmit(control);
    } catch {
      /* spec'd throw paths */
    }
  } else {
    try {
      // Read off the form behind the proxy: a control named "reset" must not shadow it.
      formBehindProxy(form).reset.call(form);
    } catch {
      /* unlikely */
    }
  }
}

function formListedDescendants(root: Element): ListedElement[] {
  const out: ListedElement[] = [];
  const walk = (node: Idl.Element) => {
    const kids = node.children;
    if (!kids) return;
    for (let i = 0; i < kids.length; i++) {
      const child = kids[i];
      if (!child) continue;
      if (isFormListed(child)) out.push(child);
      walk(child);
    }
  };
  walk(root);
  return out;
}

// Tree order, for merging a form's descendants with the controls outside it and with
// form-associated custom elements.
function compareTreeOrder(a: Element, b: Element): number {
  const position = a.compareDocumentPosition(b);
  if (position & DOCUMENT_POSITION_FOLLOWING) return -1;
  if (position & DOCUMENT_POSITION_PRECEDING) return 1;
  return 0;
}

export {
  activateFormButton,
  compareTreeOrder,
  formListedDescendants,
  isDisabledInFormContext,
  isFormListed,
  resolveFormOwner,
};
