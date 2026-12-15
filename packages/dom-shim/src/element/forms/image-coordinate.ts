// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// The selected coordinate of an image button: each activation sets it, and the entry list reads it.
// https://html.spec.whatwg.org/#image-button-state-(type=image)
import { ksInternals } from "../../internals.js";
import { getComputedStyleValueForAuthId } from "../../state.js";
import { isHtmlTag } from "../html-tag.js";
import { inputTypeOf } from "./input-state.js";
import { isDisabledInFormContext } from "./listed.js";

const selectedCoordinates = new WeakMap<object, readonly [x: number, y: number]>();

export function imageSelectedCoordinate(input: object): readonly [x: number, y: number] {
  return selectedCoordinates.get(input) ?? [0, 0];
}

// Chrome keeps the coordinate on the image input type, so a type change drops it.
export function clearImageCoordinate(input: object): void {
  selectedCoordinates.delete(input);
}

// Chrome rounds the click location with std::round, which rounds halves away from zero.
const roundHalfAwayFromZero = (v: number) => Math.sign(v) * Math.round(Math.abs(v));

// Chrome selects the click's offsetX/offsetY: the point relative to the padding box, mapped through
// the element's transform. Scale is undone with the layout size; rotation and skew are not mapped.
// A disabled or formless button ignores the click and keeps its coordinate, as in Chrome. One with
// no pointer position (click(), implicit submission) selects (0, 0).
export function selectImageCoordinate(input: unknown, clientX?: number, clientY?: number): void {
  if (!isHtmlTag(input, "input") || inputTypeOf(input) !== "image") return;
  if (isDisabledInFormContext(input) || !input.form) return;
  if (typeof clientX !== "number" || typeof clientY !== "number") {
    selectedCoordinates.set(input, [0, 0]);
    return;
  }
  const rect = input.getBoundingClientRect();
  const px = (name: string) =>
    parseFloat(getComputedStyleValueForAuthId?.(input._id, name) ?? "") || 0;
  const scaleX = input.offsetWidth > 0 && rect.width > 0 ? rect.width / input.offsetWidth : 1;
  const scaleY = input.offsetHeight > 0 && rect.height > 0 ? rect.height / input.offsetHeight : 1;
  const x = (clientX - rect.left) / scaleX - px("border-left-width");
  const y = (clientY - rect.top) / scaleY - px("border-top-width");
  selectedCoordinates.set(input, [roundHalfAwayFromZero(x), roundHalfAwayFromZero(y)]);
}

ksInternals.selectImageCoordinate = selectImageCoordinate;
