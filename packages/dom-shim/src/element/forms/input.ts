// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Implements HTMLInputElement values, checkedness, type-specific state, files, and selection.

import type * as Idl from "../../idl/types.generated.js";
import { dom } from "../../state.js";
import { inputState } from "../../registries.js";
import { markDamageNode, bumpMutationSeq } from "../../mutations/seq.js";
import {
  fileInputFiles,
  setInputFiles,
  fileInputLists,
  fileListFor,
  getInputFiles,
  isKsFileList,
  setInputFileList,
} from "../../file-input.js";
import {
  isSteppable,
  parseByType,
  serializeByType,
  acceptsValueAsDate,
  valueAsDateFromString,
  valueAsDateToString,
} from "../../input-types.js";
import {
  defineReflectedBoolean,
  defineReflectedEnumWithDefaults,
  defineReflectedString,
  defineReflectedUrl,
  defineReflectedUnsignedLong,
  defineReflectedNonNegativeLong,
  defineReflectedLimitedPositiveUnsignedLong,
} from "../reflect.js";
import {
  ksApplyStep,
  ksStepArg,
  inputTypeOf,
  inputStateOf,
  inputValueMode,
  ksSanitizeInputValue,
  ksPushInputText,
  uncheckSiblingRadios,
} from "./input-state.js";
import { activateFormButton, resolveFormOwner } from "./listed.js";
import { clearImageCoordinate, selectImageCoordinate } from "./image-coordinate.js";
import type { KsMouseEvent } from "../../events/event.js";
import {
  supportsSelection,
  ksCollapseSelectionToEnd,
  installSelectionMixin,
  type SelectionMember,
} from "./selection.js";
import { installValidityMixin, type ValidityMember } from "./validity.js";
import { labelsForControl } from "./labelable.js";
import { elementWithIdInTree } from "../html-tag.js";
import { activationBehavior, attributeChangeSteps, editedSinceFocus } from "../element.js";
import { HTMLElement } from "../html-element.js";
import { HTMLDataListElement } from "../html-classes.js";
import type { HTMLFormElement } from "./form.js";

interface HTMLInputElement extends Pick<
  Idl.HTMLInputElement,
  | ValidityMember
  | SelectionMember
  | "alpha"
  | "switch"
  | "colorSpace"
  | "dirName"
  | "useMap"
  | "accept"
  | "alt"
  | "height"
  | "width"
  | "formAction"
  | "formEnctype"
  | "formMethod"
  | "formNoValidate"
  | "formTarget"
  | "popoverTargetElement"
  | "popoverTargetAction"
  | "align"
> {}

class HTMLInputElement extends HTMLElement implements Idl.HTMLInputElement {
  stepUp(n?: number): void {
    ksApplyStep(this, ksStepArg(arguments.length ? n : 1));
  }
  stepDown(n?: number): void {
    ksApplyStep(this, -ksStepArg(arguments.length ? n : 1));
  }
  showPicker() {
    const t = inputTypeOf(this);
    const applicable = new Set([
      "date",
      "month",
      "week",
      "time",
      "datetime-local",
      "color",
      "file",
    ]);
    if (!applicable.has(t)) {
      throw new DOMException(
        "showPicker: not supported on input[type=" + t + "]",
        "InvalidStateError",
      );
    }
  }
  get type() {
    return inputTypeOf(this);
  }
  set type(v) {
    this.setAttribute("type", String(v));
  }
  get value() {
    const s = inputStateOf(this);
    const t = inputTypeOf(this);
    const mode = inputValueMode(t);
    const attr = this.getAttribute("value");
    if (mode === "value") {
      if (s.valueDirty) return s.value;
      return ksSanitizeInputValue(this, attr == null ? "" : attr);
    }
    if (mode === "default") return attr == null ? "" : attr;
    if (mode === "default/on") return attr == null ? "on" : attr;
    const files = fileInputFiles.get(this._id);
    if (files && files.length > 0) {
      return "C:\\fakepath\\" + (files[0].name || "");
    }
    return "";
  }
  set value(v) {
    const s = inputStateOf(this);
    const t = inputTypeOf(this);
    const mode = inputValueMode(t);
    const str = v === null ? "" : String(v);
    if (mode === "filename") {
      if (str !== "") {
        throw new DOMException(
          "HTMLInputElement.value: setting non-empty value on file input not allowed",
          "InvalidStateError",
        );
      }
      setInputFiles(this._id, []);
      s.valueDirty = true;
      s.value = "";
      return;
    }
    if (mode === "default" || mode === "default/on") {
      this.setAttribute("value", str);
      return;
    }
    if (s.defaultValueAttr === undefined) {
      s.defaultValueAttr = this.getAttribute("value") ?? "";
    }
    const beforeValue = this.value;
    s.valueDirty = true;
    s.value = ksSanitizeInputValue(this, str);
    ksPushInputText(this, s.value);
    if (supportsSelection(this) && s.value !== beforeValue) {
      ksCollapseSelectionToEnd(this);
    }
  }
  get defaultValue() {
    const s = inputState.get(this._id);
    if (s && s.defaultValueAttr !== undefined) return s.defaultValueAttr;
    return this.getAttribute("value") || "";
  }
  set defaultValue(v) {
    const str = String(v);
    this.setAttribute("value", str);
    inputStateOf(this).defaultValueAttr = str;
  }
  ksMarkUserEdited(): void {
    inputStateOf(this).userEdited = true;
    editedSinceFocus.add(this);
  }
  // PageScript calls this alias so user edits are visible to focus-loss change detection.
  __ksMarkUserEdited(): void {
    this.ksMarkUserEdited();
  }
  get checked() {
    const s = inputStateOf(this);
    if (s.checkedDirty) return s.checked;
    return this.hasAttribute("checked");
  }
  set checked(v) {
    const s = inputStateOf(this);
    const bool = !!v;
    if (s.checkedDirty && s.checked === bool) return;
    s.checkedDirty = true;
    s.checked = bool;
    try {
      dom.setCheckboxChecked(this._id, bool);
    } catch {}
    markDamageNode(this._id);
    bumpMutationSeq();
    if (bool && inputTypeOf(this) === "radio") {
      const name = this.getAttribute("name");
      if (name) {
        uncheckSiblingRadios(this, name);
      }
    }
  }
  get defaultChecked() {
    return this.hasAttribute("checked");
  }
  set defaultChecked(v) {
    if (v) this.setAttribute("checked", "");
    else this.removeAttribute("checked");
  }
  get indeterminate() {
    const s = inputStateOf(this);
    return !!s.indeterminate;
  }
  set indeterminate(v) {
    const s = inputStateOf(this);
    s.indeterminate = !!v;
  }
  get name() {
    return this.getAttribute("name") || "";
  }
  set name(v) {
    this.setAttribute("name", String(v));
  }
  get placeholder() {
    return this.getAttribute("placeholder") || "";
  }
  set placeholder(v) {
    this.setAttribute("placeholder", String(v));
  }
  get autocomplete() {
    return this.getAttribute("autocomplete") || "";
  }
  set autocomplete(v) {
    this.setAttribute("autocomplete", String(v));
  }
  get pattern() {
    return this.getAttribute("pattern") || "";
  }
  set pattern(v) {
    this.setAttribute("pattern", String(v));
  }
  get min() {
    return this.getAttribute("min") || "";
  }
  set min(v) {
    this.setAttribute("min", String(v));
  }
  get max() {
    return this.getAttribute("max") || "";
  }
  set max(v) {
    this.setAttribute("max", String(v));
  }
  get step() {
    return this.getAttribute("step") || "";
  }
  set step(v) {
    this.setAttribute("step", String(v));
  }
  get required() {
    return this.hasAttribute("required");
  }
  set required(v) {
    if (v) this.setAttribute("required", "");
    else this.removeAttribute("required");
  }
  get disabled() {
    return this.hasAttribute("disabled");
  }
  set disabled(v) {
    if (v) this.setAttribute("disabled", "");
    else this.removeAttribute("disabled");
  }
  get readOnly() {
    return this.hasAttribute("readonly");
  }
  set readOnly(v) {
    if (v) this.setAttribute("readonly", "");
    else this.removeAttribute("readonly");
  }
  get autofocus() {
    return this.hasAttribute("autofocus");
  }
  set autofocus(v) {
    if (v) this.setAttribute("autofocus", "");
    else this.removeAttribute("autofocus");
  }
  get multiple() {
    return this.hasAttribute("multiple");
  }
  set multiple(v) {
    if (v) this.setAttribute("multiple", "");
    else this.removeAttribute("multiple");
  }
  get maxLength() {
    const v = this.getAttribute("maxlength");
    if (v == null) return -1;
    const n = parseInt(v, 10);
    return Number.isNaN(n) ? -1 : n;
  }
  set maxLength(v) {
    this.setAttribute("maxlength", String(v));
  }
  get minLength() {
    const v = this.getAttribute("minlength");
    if (v == null) return -1;
    const n = parseInt(v, 10);
    return Number.isNaN(n) ? -1 : n;
  }
  set minLength(v) {
    this.setAttribute("minlength", String(v));
  }
  get size() {
    const v = this.getAttribute("size");
    if (v == null) return 20;
    const n = parseInt(v, 10);
    return Number.isNaN(n) || n <= 0 ? 20 : n;
  }
  set size(v) {
    this.setAttribute("size", String(v));
  }
  get valueAsNumber() {
    const t = inputTypeOf(this);
    if (!isSteppable(t)) return NaN;
    const parsed = parseByType(t, this.value);
    return parsed == null ? NaN : parsed;
  }
  set valueAsNumber(v) {
    const n = Number(v);
    if (n === Infinity || n === -Infinity) {
      throw new TypeError("valueAsNumber: value is infinite");
    }
    const t = inputTypeOf(this);
    if (!isSteppable(t)) {
      throw new DOMException(
        "valueAsNumber: not supported on input[type=" + t + "]",
        "InvalidStateError",
      );
    }
    if (Number.isNaN(n)) {
      this.value = "";
      return;
    }
    const s = serializeByType(t, n);
    this.value = parseByType(t, s) == null ? "" : s;
  }
  get valueAsDate() {
    const t = inputTypeOf(this);
    if (!acceptsValueAsDate(t)) return null;
    return valueAsDateFromString(t, this.value);
  }
  set valueAsDate(v) {
    const t = inputTypeOf(this);
    if (!acceptsValueAsDate(t)) {
      throw new DOMException(
        "valueAsDate: not supported on input[type=" + t + "]",
        "InvalidStateError",
      );
    }
    if (v !== null && !(v instanceof Date)) {
      throw new TypeError("valueAsDate: expected Date or null");
    }
    const s = valueAsDateToString(t, v);
    this.value = s == null ? "" : s;
  }
  get form(): HTMLFormElement | null {
    return resolveFormOwner(this);
  }
  get list() {
    const ref = this.getAttribute("list");
    if (!ref) return null;
    const el = elementWithIdInTree(this, ref);
    // The first element with that ID decides: a non-datalist there never falls through
    // to a later datalist with the same ID.
    return el instanceof HTMLDataListElement ? el : null;
  }
  get labels() {
    // HTML 4.10.4: non-labelable controls (input type=hidden) return null.
    if (inputTypeOf(this) === "hidden") return null;
    return labelsForControl(this);
  }
  get files() {
    if (inputTypeOf(this) !== "file") return null;
    const assigned = fileInputLists.get(this._id);
    if (assigned) return assigned;
    return fileListFor(getInputFiles(this._id));
  }
  set files(v: Idl.FileList | null) {
    if (inputTypeOf(this) !== "file") return;
    if (v === null || v === undefined) return;
    if (!isKsFileList(v)) {
      throw new TypeError("files: value is not a FileList");
    }
    setInputFileList(this._id, v);
    bumpMutationSeq();
  }
  select() {
    /* no-op stub */
  }
  setSelectionRange(_start: number, _end: number, _dir?: string) {
    /* no-op stub */
  }
  [attributeChangeSteps](localName: string, value: string | null): void {
    super[attributeChangeSteps](localName, value);
    if (localName === "type" && inputTypeOf(this) !== "image") clearImageCoordinate(this);
    if (localName !== "checked") return;
    // If script has not changed the checked state, the checked attribute sets it.
    // https://html.spec.whatwg.org/#attr-input-checked
    const type = inputTypeOf(this);
    if (type !== "checkbox" && type !== "radio") return;
    const state = inputState.get(this._id);
    const checked = state?.checkedDirty ? !!state.checked : value !== null;
    try {
      dom.setCheckboxChecked(this._id, checked);
    } catch {}
    if (checked && !state?.checkedDirty && type === "radio") {
      const name = this.getAttribute("name");
      if (name) uncheckSiblingRadios(this, name);
    }
  }
  [activationBehavior](event?: KsMouseEvent): void {
    const type = inputTypeOf(this);
    // A dispatched click selects its own position; click() has none and selects (0, 0).
    if (type === "image") selectImageCoordinate(this, event?.clientX, event?.clientY);
    if (type === "submit" || type === "image") activateFormButton(this, "submit");
    else if (type === "reset") activateFormButton(this, "reset");
  }
}

installValidityMixin(HTMLInputElement);
installSelectionMixin(HTMLInputElement);

defineReflectedBoolean(HTMLInputElement.prototype, "alpha", "alpha");
defineReflectedBoolean(HTMLInputElement.prototype, "switch", "switch");
defineReflectedEnumWithDefaults(
  HTMLInputElement.prototype,
  "colorSpace",
  "colorspace",
  ["limited-srgb", "display-p3"],
  "limited-srgb",
  "limited-srgb",
);

defineReflectedString(HTMLInputElement.prototype, "dirName", "dirname");
defineReflectedString(HTMLInputElement.prototype, "useMap", "usemap");
defineReflectedString(HTMLInputElement.prototype, "accept", "accept");
defineReflectedString(HTMLInputElement.prototype, "alt", "alt");
defineReflectedUrl(HTMLInputElement.prototype, "src", "src");
defineReflectedUnsignedLong(HTMLInputElement.prototype, "height", "height", 0);
defineReflectedUnsignedLong(HTMLInputElement.prototype, "width", "width", 0);
defineReflectedNonNegativeLong(HTMLInputElement.prototype, "minLength", "minlength", -1);
defineReflectedNonNegativeLong(HTMLInputElement.prototype, "maxLength", "maxlength", -1);
defineReflectedLimitedPositiveUnsignedLong(HTMLInputElement.prototype, "size", "size", 20);

export { HTMLInputElement };
