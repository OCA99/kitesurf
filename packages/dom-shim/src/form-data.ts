// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Implements FormData storage and builds entries from a form's successful controls.

import { KsEvent } from "./events/event.js";
import { fileInputFiles } from "./file-input.js";
import {
  HTMLFormElement,
  HTMLButtonElement,
  HTMLInputElement,
  HTMLTextAreaElement,
  HTMLSelectElement,
  HTMLFieldSetElement,
  HTMLObjectElement,
  HTMLOutputElement,
  HTMLElement,
  inputTypeOf,
  isDisabledInFormContext,
  selectOptions,
} from "./element/index.js";
import type { Element, HTMLOptionElement } from "./element/index.js";
import {
  beginFormDataConstruction,
  dirnameEntry,
  endFormDataConstruction,
  formAssociatedControlsFor,
  formAssociatedEntriesFor,
  setFormAssociatedValue,
  setFormDataFactory,
  type FormAssociatedValue,
} from "./element/forms/submission.js";
import { compareTreeOrder } from "./element/forms/listed.js";
import { imageSelectedCoordinate } from "./element/forms/image-coordinate.js";
import { ksGlobal } from "./state.js";
import { formBehindProxy } from "./registries.js";
import type * as Idl from "./idl/types.generated.js";

type FormDataEntry = { name: string; value: string | File };

const BlobCtor: typeof Blob = ksGlobal.Blob;
const FileCtor: typeof File = ksGlobal.File;

// WebIDL USVString conversion: each unpaired surrogate becomes U+FFFD.
// https://webidl.spec.whatwg.org/#idl-USVString
function toUsvString(value: string): string {
  let result = "";
  for (let i = 0; i < value.length; i++) {
    const unit = value.charCodeAt(i);
    const next = value.charCodeAt(i + 1);
    if (unit >= 0xd800 && unit <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) {
      result += value.slice(i, i + 2);
      i++;
    } else if (unit >= 0xd800 && unit <= 0xdfff) {
      result += "\uFFFD";
    } else {
      result += value[i];
    }
  }
  return result;
}

function entryValue(value: unknown, filename: string | undefined): string | File {
  if (!(value instanceof BlobCtor)) return toUsvString(String(value));
  const isFile = value instanceof FileCtor;
  if (isFile && filename === undefined) return value;
  const name = filename !== undefined ? filename : isFile ? value.name : "blob";
  return new FileCtor([value], name, {
    type: value.type,
    lastModified: isFile ? value.lastModified : undefined,
  });
}

// The two-argument append and set take a USVString; with a filename, the
// value must be a Blob. Anything with a numeric size and a string type
// counts.
function requireBlobWithFilename(value: unknown, method: string): void {
  const isBlobLike =
    value !== null &&
    typeof value === "object" &&
    typeof Reflect.get(value, "size") === "number" &&
    typeof Reflect.get(value, "type") === "string";
  if (!isBlobLike) {
    throw new TypeError("FormData." + method + ": value must be a Blob when filename is provided");
  }
}

function appendFileEntries(entries: FormDataEntry[], name: string, files: File[]) {
  if (files.length === 0) {
    entries.push({ name, value: new FileCtor([], "") });
    return;
  }
  for (const file of files) entries.push({ name, value: file });
}

class FormData implements Idl.FormData {
  #entries: FormDataEntry[] = [];
  // Dispatches `formdata` before collecting fields. A non-form argument or a submitter that is
  // not a submit button throws TypeError; one another form owns throws "NotFoundError".
  // https://xhr.spec.whatwg.org/#dom-formdata
  constructor(form?: Idl.HTMLFormElement, submitter?: Idl.HTMLElement | null) {
    if (form == null) return;
    if (!(form instanceof HTMLFormElement)) {
      throw new TypeError("FormData constructor: argument must be an HTMLFormElement");
    }
    let submitterEl: HTMLInputElement | HTMLButtonElement | null = null;
    if (submitter !== undefined && submitter !== null) {
      const ok =
        (submitter instanceof HTMLButtonElement && submitter.type === "submit") ||
        (submitter instanceof HTMLInputElement &&
          (inputTypeOf(submitter) === "submit" || inputTypeOf(submitter) === "image"));
      if (!ok) throw new TypeError("FormData constructor: the submitter is not a submit button");
      if (submitter.form !== form) {
        throw new (ksGlobal.DOMException || Error)(
          "FormData constructor: the submitter's form owner is not the form",
          "NotFoundError",
        );
      }
      submitterEl = submitter;
    }
    const els = formBehindProxy(form).elements;
    const associated = formAssociatedControlsFor(form);
    let nextAssociated = 0;
    // Emit each form-associated control before the next native control in tree order.
    const appendAssociatedBefore = (control: Element) => {
      while (nextAssociated < associated.length) {
        const candidate = associated[nextAssociated];
        if (compareTreeOrder(candidate, control) >= 0) return;
        this.#pushFormAssociatedEntries(candidate);
        nextAssociated++;
      }
    };
    for (let i = 0; i < els.length; i++) {
      const el = els[i];
      appendAssociatedBefore(el);
      const rawName = el.getAttribute && el.getAttribute("name");
      const name = rawName ? toUsvString(rawName) : "";
      if (isDisabledInFormContext(el)) continue;
      if (el instanceof HTMLFieldSetElement) continue;
      if (el instanceof HTMLObjectElement) continue;
      // An image submitter contributes name.x and name.y at its selected coordinate, or bare x
      // and y with no name, and comes before the empty-name skip; HTML "Constructing the entry
      // list".
      if (el instanceof HTMLInputElement && inputTypeOf(el) === "image") {
        if (el !== submitterEl) continue;
        const prefix = name ? name + "." : "";
        const [x, y] = imageSelectedCoordinate(el);
        this.#entries.push({ name: prefix + "x", value: String(x) });
        this.#entries.push({ name: prefix + "y", value: String(y) });
        continue;
      }
      if (!name) continue;
      if (el instanceof HTMLInputElement) {
        const t = inputTypeOf(el);
        if (t === "checkbox" || t === "radio") {
          if (!el.checked) continue;
          this.#entries.push({ name, value: toUsvString(el.value) });
        } else if (t === "submit" || t === "reset" || t === "button") {
          if (el !== submitterEl) continue;
          this.#entries.push({ name, value: toUsvString(el.value) });
          if (t === "submit") this.#pushDirnameEntry(el);
        } else if (t === "hidden" && name.toLowerCase() === "_charset_") {
          this.#entries.push({ name, value: "UTF-8" });
          this.#pushDirnameEntry(el);
        } else if (t === "file") {
          appendFileEntries(this.#entries, name, fileInputFiles.get(el._id) || []);
        } else {
          this.#entries.push({ name, value: toUsvString(el.value) });
          this.#pushDirnameEntry(el);
        }
        continue;
      }
      if (el instanceof HTMLTextAreaElement) {
        this.#entries.push({ name, value: toUsvString(el.value) });
        this.#pushDirnameEntry(el);
        continue;
      }
      if (el instanceof HTMLSelectElement) {
        const opts: HTMLOptionElement[] = selectOptions(el);
        for (const o of opts) {
          if (o.selected && !o.disabled) {
            this.#entries.push({ name, value: toUsvString(o.value) });
          }
        }
        continue;
      }
      if (el instanceof HTMLButtonElement) {
        if (el !== submitterEl) continue;
        this.#entries.push({ name, value: toUsvString(el.value) });
        continue;
      }
      if (el instanceof HTMLOutputElement) {
        continue;
      }
    }
    while (nextAssociated < associated.length) {
      this.#pushFormAssociatedEntries(associated[nextAssociated]);
      nextAssociated++;
    }

    // Fire after collecting so handlers see the user-agent entries, and keep anything they append
    // to event.formData. A listener that constructs another FormData for the same form re-enters
    // a running construction, which HTML reports as InvalidStateError.
    // https://html.spec.whatwg.org/multipage/form-control-infrastructure.html
    if (!beginFormDataConstruction(form)) {
      throw new (ksGlobal.DOMException || Error)(
        "FormData constructor: the form is already constructing an entry list",
        "InvalidStateError",
      );
    }
    try {
      // FormDataEvent's pinned IDL omits the shim's formData property.
      const fdEv = new KsEvent("formdata", { bubbles: true, cancelable: false }) as KsEvent & {
        formData: FormData;
      };
      fdEv.formData = this;
      formBehindProxy(form).dispatchEvent.call(form, fdEv);
    } catch {
    } finally {
      endFormDataConstruction(form);
    }
  }
  #pushDirnameEntry(control: Element): void {
    const entry = dirnameEntry(control);
    if (entry) this.#entries.push({ name: toUsvString(entry[0]), value: entry[1] });
  }
  #pushFormAssociatedEntries(control: Element): void {
    for (const [entryName, associatedValue] of formAssociatedEntriesFor(control)) {
      this.#entries.push({
        name: toUsvString(entryName),
        value: associatedValue instanceof FileCtor ? associatedValue : toUsvString(associatedValue),
      });
    }
  }
  append(name: string, value: string | Idl.Blob, filename?: string) {
    if (arguments.length >= 3) requireBlobWithFilename(value, "append");
    // WebIDL DOMString conversion: null and undefined become "null" and
    // "undefined".
    const fname = filename !== undefined ? toUsvString(String(filename)) : undefined;
    this.#entries.push({ name: toUsvString(String(name)), value: entryValue(value, fname) });
  }
  delete(name: string) {
    const n = toUsvString(String(name));
    this.#entries = this.#entries.filter((e) => e.name !== n);
  }
  get(name: string) {
    const n = toUsvString(String(name));
    for (const e of this.#entries) {
      if (e.name === n) return e.value;
    }
    return null;
  }
  getAll(name: string) {
    const n = toUsvString(String(name));
    return this.#entries.filter((e) => e.name === n).map((e) => e.value);
  }
  has(name: string) {
    const n = toUsvString(String(name));
    return this.#entries.some((e) => e.name === n);
  }
  set(name: string, value: string | Idl.Blob, filename?: string) {
    if (arguments.length >= 3) requireBlobWithFilename(value, "set");
    const n = toUsvString(String(name));
    const fname = filename !== undefined ? toUsvString(String(filename)) : undefined;
    const e: FormDataEntry = { name: n, value: entryValue(value, fname) };
    const out: FormDataEntry[] = [];
    let replaced = false;
    for (const cur of this.#entries) {
      if (cur.name === n) {
        if (!replaced) {
          out.push(e);
          replaced = true;
        }
      } else {
        out.push(cur);
      }
    }
    if (!replaced) out.push(e);
    this.#entries = out;
  }
  *keys(): IterableIterator<string> {
    for (const e of this.#entries) yield e.name;
  }
  *values(): IterableIterator<string | File> {
    for (const e of this.#entries) yield e.value;
  }
  *entries(): IterableIterator<[string, string | File]> {
    for (const e of this.#entries) {
      const entry: [string, string | File] = [e.name, e.value];
      yield entry;
    }
  }
  forEach(
    callback: (value: string | File, key: string, parent: FormData) => void,
    thisArg?: unknown,
  ): void {
    for (const e of this.#entries) {
      callback.call(thisArg, e.value, e.name, this);
    }
  }
  [Symbol.iterator](): IterableIterator<[string, string | File]> {
    return this.entries();
  }
  get [Symbol.toStringTag](): "FormData" {
    return "FormData";
  }
}

function toFormAssociatedValue(value: unknown): FormAssociatedValue | null {
  if (value === null || value === undefined) return null;
  if (typeof value === "string") return { kind: "string", value };
  if (value instanceof FileCtor) return { kind: "file", value };
  if (value instanceof FormData) {
    return { kind: "entries", entries: Array.from(value.entries()) };
  }
  throw new (ksGlobal.DOMException || Error)(
    "ElementInternals.setFormValue: value must be a string, File, FormData, or null",
    "TypeError",
  );
}

// html-element.ts installs a no-op attachInternals until ElementInternals owns
// submission values; keep the value here so form collection can read it.
interface InternalsWithFormValue {
  setFormValue?: (value: unknown, state?: unknown) => void;
}
const attachInternals = HTMLElement.prototype.attachInternals;
HTMLElement.prototype.attachInternals = function (this: HTMLElement): object {
  const internals = attachInternals.call(this) as InternalsWithFormValue;
  internals.setFormValue = (value: unknown) => {
    // Only a form-associated custom element (a static formAssociated) submits a value.
    const ctor: unknown = Reflect.get(this, "constructor");
    if (ctor === null || (typeof ctor !== "object" && typeof ctor !== "function")) return;
    if (Reflect.get(ctor, "formAssociated") !== true) return;
    setFormAssociatedValue(this, toFormAssociatedValue(value));
  };
  return internals;
};

// The submission path dispatches formdata through an empty FormData.
setFormDataFactory(() => new FormData());

export { FormData };
