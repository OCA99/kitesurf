// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Collects successful form controls and encodes URL-encoded or multipart submissions.

import { elementDocument, ksGlobal } from "../../state.js";
import {
  encodeHtmlBytes,
  urlencodedSerialize,
  encodingForLabel,
  outputEncoding,
  characterSetOf,
} from "../../text-encoding.js";
import { fileInputFiles, binaryString } from "../../file-input.js";
import { inputTypeOf } from "./input-state.js";
import { imageSelectedCoordinate } from "./image-coordinate.js";
import { isDisabledInFormContext } from "./listed.js";
import { selectedOptionsOf, isOptionEffectivelyDisabled } from "./select-options.js";
import { Element, elementAttributes } from "../element.js";
import { formBehindProxy } from "../../registries.js";
import { KsEvent } from "../../events/event.js";
import type { HTMLFormElement } from "./form.js";
import type { HTMLInputElement } from "./input.js";
import { isHtmlTag } from "../html-tag.js";
import { compareTreeOrder, resolveFormOwner } from "./listed.js";

type SubmissionFile = File & { __ksBits?: string };
type SubmissionEntry = [name: string, value: string | SubmissionFile];

interface SubmissionFormData {
  append(name: string, value: string | Blob, filename?: string): void;
  entries(): IterableIterator<[string, string | File]>;
}

type FormDataFactory = () => SubmissionFormData;
let formDataFactory: FormDataFactory | null = null;
function setFormDataFactory(factory: FormDataFactory | null): void {
  formDataFactory = factory;
}

type FormAssociatedValue =
  | { readonly kind: "string"; readonly value: string }
  | { readonly kind: "file"; readonly value: File }
  | { readonly kind: "entries"; readonly entries: ReadonlyArray<[string, string | File]> };
const formAssociatedValues = new WeakMap<object, FormAssociatedValue>();

function setFormAssociatedValue(element: object, value: FormAssociatedValue | null): void {
  if (value === null) formAssociatedValues.delete(element);
  else formAssociatedValues.set(element, value);
}

// The dirname entry's value is the control's directionality. Only these input
// types submit it; the rest still have a directionality but no dirname entry.
// https://html.spec.whatwg.org/#submitting-element-directionality:-the-dirname-attribute
const DIRNAME_INPUT_TYPES = new Set([
  "hidden",
  "text",
  "search",
  "tel",
  "url",
  "email",
  "password",
  "submit",
]);

const RTL_STRONG_RE = /[\u0590-\u08FF\uFB1D-\uFDFF\uFE70-\uFEFF]/;
const LTR_STRONG_RE =
  /[A-Za-z\u00C0-\u02AF\u0370-\u058F\u0900-\u1FFF\u2C00-\uD7FF\uF900-\uFAFF\uFF21-\uFF3A\uFF41-\uFF5A]/;

function firstStrongDirection(text: string): "ltr" | "rtl" {
  for (const character of text) {
    if (RTL_STRONG_RE.test(character)) return "rtl";
    if (LTR_STRONG_RE.test(character)) return "ltr";
  }
  return "ltr";
}

function explicitDirectionality(element: Element): "ltr" | "rtl" | "auto" | null {
  const raw = element.getAttribute("dir");
  if (raw === null) return null;
  const direction = raw.toLowerCase();
  if (direction === "ltr" || direction === "rtl" || direction === "auto") return direction;
  return null;
}

function controlText(control: Element): string {
  if (isHtmlTag(control, "input") || isHtmlTag(control, "textarea")) return control.value;
  return control.textContent ?? "";
}

function directionalityOf(control: Element): "ltr" | "rtl" {
  // Telephone inputs are ltr when dir is undefined, regardless of ancestors.
  if (
    isHtmlTag(control, "input") &&
    inputTypeOf(control) === "tel" &&
    explicitDirectionality(control) === null
  ) {
    return "ltr";
  }
  let element: Element | null = control;
  let hops = 0;
  while (element && hops++ < 64) {
    const direction = explicitDirectionality(element);
    if (direction === "ltr" || direction === "rtl") return direction;
    if (direction === "auto") {
      const text = element === control ? controlText(control) : controlText(element);
      return firstStrongDirection(text);
    }
    element = element.parentElement;
  }
  return "ltr";
}

function dirnameEntry(control: Element): [string, string] | null {
  const dirname = control.getAttribute("dirname");
  if (!dirname) return null;
  if (isHtmlTag(control, "input")) {
    if (!DIRNAME_INPUT_TYPES.has(inputTypeOf(control))) return null;
  } else if (!isHtmlTag(control, "textarea")) {
    return null;
  }
  return [dirname, directionalityOf(control)];
}

function appendDirnameEntry(entries: SubmissionEntry[], control: Element): void {
  const entry = dirnameEntry(control);
  if (entry) entries.push(entry);
}

function appendInputEntries(
  entries: SubmissionEntry[],
  name: string,
  input: HTMLInputElement,
  submitter: unknown,
  encoding: string,
) {
  const type = inputTypeOf(input);
  if (type === "checkbox" || type === "radio") {
    if (input.checked) entries.push([name, input.value]);
  } else if (type === "submit" || type === "reset" || type === "button") {
    if (input === submitter) {
      entries.push([name, input.value]);
      if (type === "submit") appendDirnameEntry(entries, input);
    }
  } else if (type === "hidden" && name.toLowerCase() === "_charset_") {
    entries.push([name, encoding]);
    appendDirnameEntry(entries, input);
  } else if (type === "file") {
    const files = fileInputFiles.get(input._id) || [];
    if (files.length === 0) entries.push([name, new ksGlobal.File([], "")]);
    else for (const file of files) entries.push([name, file]);
  } else {
    entries.push([name, input.value]);
    appendDirnameEntry(entries, input);
  }
}

// Guards the formdata event against re-entry when a listener constructs another
// FormData for the same form.
const constructingEntryList = new WeakSet<object>();

function beginFormDataConstruction(form: object): boolean {
  if (constructingEntryList.has(form)) return false;
  constructingEntryList.add(form);
  return true;
}

function endFormDataConstruction(form: object): void {
  constructingEntryList.delete(form);
}

// The event sees the user-agent entries and any entry a listener appends to
// event.formData becomes part of the submission.
// https://html.spec.whatwg.org/#constructing-form-data-set
function dispatchFormDataEvent(
  form: HTMLFormElement,
  initial: SubmissionEntry[],
): SubmissionEntry[] {
  const factory = formDataFactory;
  if (!factory || !beginFormDataConstruction(form)) return initial;
  try {
    const formData = factory();
    for (const [name, value] of initial) formData.append(name, value);
    const event = new KsEvent("formdata", { bubbles: true, cancelable: false }) as KsEvent & {
      formData: SubmissionFormData;
    };
    event.formData = formData;
    try {
      formBehindProxy(form).dispatchEvent.call(form, event);
    } catch {}
    const entries: SubmissionEntry[] = [];
    for (const [name, value] of formData.entries()) entries.push([name, value]);
    return entries;
  } finally {
    endFormDataConstruction(form);
  }
}

interface QuerySelectorTree {
  querySelectorAll(selector: string): Iterable<unknown>;
}

// A document, detached document or shadow root queries only its own tree.
function isQuerySelectorTree(root: object): root is QuerySelectorTree {
  return typeof Reflect.get(root, "querySelectorAll") === "function";
}

// Form-associated custom elements contribute the value set through
// ElementInternals.setFormValue. They are not in form.elements, so collect the ones this
// form owns: its descendants plus the controls that associate through its ID, as
// form.elements does. They merge into the entry list in tree order.
function formAssociatedControlsFor(form: HTMLFormElement): Element[] {
  const behind = formBehindProxy(form);
  const controls: Element[] = [];
  const seen = new Set<Element>();
  const collect = (candidate: unknown) => {
    if (!(candidate instanceof Element) || seen.has(candidate)) return;
    seen.add(candidate);
    if (!formAssociatedValues.has(candidate)) return;
    const owner = resolveFormOwner(candidate);
    if (owner === null || formBehindProxy(owner) !== behind) return;
    controls.push(candidate);
  };
  try {
    for (const candidate of behind.querySelectorAll("*")) collect(candidate);
  } catch {}
  try {
    const root = behind.getRootNode();
    if (isQuerySelectorTree(root)) {
      for (const candidate of root.querySelectorAll("[form]")) collect(candidate);
    }
  } catch {}
  controls.sort(compareTreeOrder);
  return controls;
}

// One control's submission entries. A form-associated custom element whose form owner is
// another form, or that is disabled, contributes nothing.
function formAssociatedEntriesFor(control: Element): SubmissionEntry[] {
  const entries: SubmissionEntry[] = [];
  const value = formAssociatedValues.get(control);
  if (!value) return entries;
  if (isDisabledInFormContext(control)) return entries;
  if (value.kind === "entries") {
    for (const [name, entryValue] of value.entries) entries.push([name, entryValue]);
    return entries;
  }
  const name = control.getAttribute("name");
  if (!name) return entries;
  entries.push([name, value.value]);
  return entries;
}

function collectFormEntries(
  form: HTMLFormElement,
  submitter: unknown,
  encoding: string,
): SubmissionEntry[] {
  const entries: SubmissionEntry[] = [];
  const associated = formAssociatedControlsFor(form);
  let nextAssociated = 0;
  // Emit each form-associated control before the next native control in tree order.
  const appendAssociatedBefore = (control: Element) => {
    while (nextAssociated < associated.length) {
      const candidate = associated[nextAssociated];
      if (compareTreeOrder(candidate, control) >= 0) return;
      entries.push(...formAssociatedEntriesFor(candidate));
      nextAssociated++;
    }
  };
  // The form behind the proxy: a control named "elements" must not hide the controls.
  const els = formBehindProxy(form).elements;
  for (let i = 0; i < els.length; i++) {
    const el: unknown = els[i];
    if (el instanceof Element) appendAssociatedBefore(el);
    if (
      !isHtmlTag(el, "input") &&
      !isHtmlTag(el, "textarea") &&
      !isHtmlTag(el, "select") &&
      !isHtmlTag(el, "button")
    )
      continue;
    const name = el.getAttribute("name");
    if (isDisabledInFormContext(el)) continue;
    // An image submitter contributes name.x and name.y at its selected coordinate, or bare x
    // and y with no name, and comes before the empty-name skip; HTML "Constructing the entry
    // list".
    if (isHtmlTag(el, "input") && inputTypeOf(el) === "image") {
      if (el === submitter) {
        const prefix = typeof name === "string" && name ? name + "." : "";
        const [x, y] = imageSelectedCoordinate(el);
        entries.push([prefix + "x", String(x)]);
        entries.push([prefix + "y", String(y)]);
      }
      continue;
    }
    if (typeof name !== "string" || !name) continue;
    if (isHtmlTag(el, "input")) {
      appendInputEntries(entries, name, el, submitter, encoding);
      continue;
    } else if (isHtmlTag(el, "textarea")) {
      entries.push([name, el.value]);
      appendDirnameEntry(entries, el);
    } else if (isHtmlTag(el, "select")) {
      for (const o of selectedOptionsOf(el)) {
        if (!isOptionEffectivelyDisabled(o)) entries.push([name, o.value]);
      }
    } else if (isHtmlTag(el, "button")) {
      if (el === submitter) entries.push([name, el.value]);
    }
  }
  while (nextAssociated < associated.length) {
    entries.push(...formAssociatedEntriesFor(associated[nextAssociated]));
    nextAssociated++;
  }
  return dispatchFormDataEvent(form, entries);
}

const isFileEntry = (v: unknown): v is SubmissionFile =>
  typeof v === "object" &&
  v !== null &&
  "name" in v &&
  typeof v.name === "string" &&
  "size" in v &&
  typeof v.size === "number" &&
  "arrayBuffer" in v &&
  typeof v.arrayBuffer === "function";
function multipartEscape(s: unknown) {
  return String(s).replace(/\r/g, "%0D").replace(/\n/g, "%0A").replace(/"/g, "%22");
}
function sanitizeMimeType(t: unknown) {
  const s = String(t || "").replace(
    /[^\x21\x23-\x27\x2A\x2B\x2D-\x2E\x30-\x39\x41-\x5A\x5E-\x7E\/=; \t]/g,
    "",
  );
  return s || "application/octet-stream";
}
const _KsGetRandomValues = (() => {
  // Capture the page-mutable crypto method before page code can replace it.
  const c = ksGlobal.crypto;
  const fn = c && c.getRandomValues;
  return fn ? fn.bind(c) : null;
})();
function generateMultipartBoundary() {
  const bytes = new Uint8Array(18);
  if (_KsGetRandomValues) _KsGetRandomValues(bytes);
  let hex = "";
  for (let i = 0; i < bytes.length; i++) {
    hex += bytes[i].toString(16).padStart(2, "0");
  }
  return "----kitesurfFormBoundary" + hex;
}
// Capture TextEncoder before page code can replace the global constructor.
const _MPEncoder = new ksGlobal.TextEncoder();
function encodeFormBody(
  enctype: string,
  entries: readonly SubmissionEntry[],
  encoding: string,
): { body: string; contentType: string } {
  // The parent decodes this JSON string one code unit at a time to recover request bytes.
  const toLatin1Wire = (s: string): string =>
    binaryString(encodeHtmlBytes(encoding, s) ?? _MPEncoder.encode(s));
  if (enctype === "text/plain") {
    let body = "";
    for (const [n, v] of entries) {
      body += toLatin1Wire(`${n}=${isFileEntry(v) ? v.name : v}\r\n`);
    }
    return { body, contentType: "text/plain" };
  }
  if (enctype === "multipart/form-data") {
    const boundary = generateMultipartBoundary();
    let body = "";
    for (const [n, v] of entries) {
      if (isFileEntry(v)) {
        const bits = typeof v.__ksBits === "string" ? v.__ksBits : "";
        body += toLatin1Wire(
          `--${boundary}\r\n` +
            `Content-Disposition: form-data; name="${multipartEscape(n)}"; filename="${multipartEscape(v.name)}"\r\n` +
            `Content-Type: ${sanitizeMimeType(v.type)}\r\n\r\n`,
        );
        body += bits;
        body += toLatin1Wire("\r\n");
      } else {
        body += toLatin1Wire(
          `--${boundary}\r\n` +
            `Content-Disposition: form-data; name="${multipartEscape(n)}"\r\n\r\n` +
            `${v}\r\n`,
        );
      }
    }
    body += toLatin1Wire(`--${boundary}--\r\n`);
    return { body, contentType: `multipart/form-data; boundary=${boundary}` };
  }
  return {
    body: urlencodedSerialize(formStringEntries(entries), encoding),
    contentType: "application/x-www-form-urlencoded",
  };
}

function formStringEntries(entries: readonly SubmissionEntry[]): Array<[string, string]> {
  return entries.map(([n, v]) => [n, isFileEntry(v) ? v.name : v]);
}

function formEncoding(form: HTMLFormElement): string {
  const accept = elementAttributes.get.call(form, "accept-charset");
  if (accept) {
    for (const token of accept.split(/[\t\n\f\r ]+/)) {
      if (!token) continue;
      const encoding = encodingForLabel(token);
      if (encoding) return outputEncoding(encoding);
    }
  }
  return outputEncoding(characterSetOf(form));
}

function namedTargetIframe(form: HTMLFormElement, name: string): Element | null {
  const doc = elementDocument(form);
  if (typeof doc.getElementsByTagName !== "function") return null;
  const frames = doc.getElementsByTagName("iframe");
  for (let i = 0; i < frames.length; i++) {
    const frame = frames[i];
    if (frame && frame.getAttribute("name") === name) return frame;
  }
  return null;
}

export {
  beginFormDataConstruction,
  collectFormEntries,
  dirnameEntry,
  directionalityOf,
  encodeFormBody,
  endFormDataConstruction,
  formAssociatedControlsFor,
  formAssociatedEntriesFor,
  formEncoding,
  formStringEntries,
  namedTargetIframe,
  setFormAssociatedValue,
  setFormDataFactory,
};
export type { FormAssociatedValue, SubmissionEntry };
