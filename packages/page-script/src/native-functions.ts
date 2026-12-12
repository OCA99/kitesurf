// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Engine-provided functions are JS shims, so they stringified as their minified source. A
// browser prints NativeFunction syntax for built-ins, and isNative checks rely on it.

import { getInternalState } from "./internal-state.js";

const nativeNames = new WeakMap<object, string>();
const realToString = Function.prototype.toString;
const REAL_NATIVE = /^function [\w$]+\(\) \{\s*\[native code\]\s*\}$/;

function propertyName(key: string | symbol): string {
  return typeof key === "symbol" ? `[${key.description ?? ""}]` : key;
}

// A workerd built-in already prints the right thing under its own name; a bound copy prints
// "function () { [native code] }" and is named "bound x", so it is ours.
export function markNative(fn: unknown, name: string, accessor = false): void {
  if (typeof fn !== "function" || nativeNames.has(fn)) return;
  let own: string;
  try {
    own = typeof fn.name === "string" ? fn.name : "";
  } catch {
    return;
  }
  const bound = own.startsWith("bound ");
  const effective = accessor || !own || bound ? name : own;
  if (!effective) return;
  // Only inspect native source when renaming would alter a host function whose own name
  // differs from `effective` (e.g. a native getter named `now` rather than `get now`); when
  // `own === effective`, `nativeNames` formats the identical `[native code]` string without
  // mutating `.name` or paying `Function.prototype.toString` across ~2,000 startup functions.
  if (own !== "" && !bound && own !== effective) {
    try {
      if (REAL_NATIVE.test(realToString.call(fn))) return;
    } catch {
      return;
    }
  }
  nativeNames.set(fn, effective);
  if (own !== effective) {
    try {
      Object.defineProperty(fn, "name", { value: effective, configurable: true });
    } catch {}
  }
}

// Every closure of one function literal has that literal's source, so one entry marks all of
// them: a factory that makes one function per name (window.ts named globals) pays no
// per-function record. An own `name` property puts a function in dictionary mode.
const nativeSources = new Set<string>();

export function markNativeSource(fn: unknown): void {
  if (typeof fn !== "function") return;
  try {
    nativeSources.add(realToString.call(fn));
  } catch {}
}

function ownName(fn: object): string {
  try {
    const name: unknown = Reflect.get(fn, "name");
    return typeof name === "string" ? name : "";
  } catch {
    return "";
  }
}

// The classic script bundle renames each top-level function declaration to keep it hoisted
// (engine/src/eval/script-bundle.ts); toString shows the name the page wrote.
const renamedFunctions = new WeakMap<object, { internal: string; name: string }>();

export function markRenamed(fn: unknown, internal: string, name: string): void {
  if (typeof fn === "function") renamedFunctions.set(fn, { internal, name });
}

let toStringInstalled = false;
export function installNativeToString(): void {
  if (toStringInstalled) return;
  toStringInstalled = true;
  const { toString } = {
    toString(this: unknown): string {
      if ((typeof this === "function" || typeof this === "object") && this !== null) {
        const name = nativeNames.get(this);
        if (name !== undefined) return `function ${name}() { [native code] }`;
        const renamed = renamedFunctions.get(this);
        if (renamed !== undefined) {
          const src = realToString.call(this as () => void);
          const at = src.indexOf(renamed.internal);
          if (at !== -1)
            return src.slice(0, at) + renamed.name + src.slice(at + renamed.internal.length);
        }
      }
      const src = realToString.call(this as () => void);
      if (typeof this === "function" && nativeSources.size > 0 && nativeSources.has(src)) {
        return `function ${ownName(this)}() { [native code] }`;
      }
      return src;
    },
  };
  nativeNames.set(toString, "toString");
  Object.defineProperty(Function.prototype, "toString", {
    value: toString,
    writable: true,
    enumerable: false,
    configurable: true,
  });
  getInternalState().markNative = markNative;
  getInternalState().markNativeSource = markNativeSource;
  getInternalState().markRenamed = markRenamed;
}

/** Marks the functions reachable from `roots` as native; the walk never enters `skip`. */
export function markEngineFunctions(roots: readonly unknown[], skip: readonly object[] = []): void {
  const MAX_OBJECT_TRAVERSAL_DEPTH = 1;
  const MAX_PROTOTYPE_CHAIN_HOPS = 8;
  const seen = new Set<object>(skip);
  const visit = (obj: unknown, depth: number, isProto: boolean): void => {
    if ((typeof obj !== "object" && typeof obj !== "function") || obj === null) return;
    if (obj === Object.prototype || obj === Function.prototype || seen.has(obj)) return;
    seen.add(obj);
    let keys: (string | symbol)[];
    try {
      keys = Reflect.ownKeys(obj);
    } catch {
      return;
    }
    const isFn = typeof obj === "function";
    for (const key of keys) {
      if (
        isFn &&
        (key === "length" ||
          key === "name" ||
          key === "prototype" ||
          key === "arguments" ||
          key === "caller")
      ) {
        continue;
      }
      try {
        visitKey(obj, key, depth, isProto);
      } catch {}
    }
  };
  const visitKey = (obj: object, key: string | symbol, depth: number, isProto: boolean): void => {
    const d = Object.getOwnPropertyDescriptor(obj, key);
    if (!d) return;
    const name = propertyName(key);
    if (d.get) markNative(d.get, `get ${name}`, true);
    if (d.set) markNative(d.set, `set ${name}`, true);
    const value = d.value;
    if (typeof value === "function") {
      markNative(value, name);
      if (isProto) return;
      if (key !== "constructor") visit(value, depth, false);
      const proto = Object.prototype.hasOwnProperty.call(value, "prototype")
        ? value.prototype
        : null;
      visitChain(proto, depth);
    } else if (
      value &&
      typeof value === "object" &&
      depth < MAX_OBJECT_TRAVERSAL_DEPTH &&
      !Array.isArray(value) &&
      !ArrayBuffer.isView(value)
    ) {
      visit(value, depth + 1, false);
      visitChain(Object.getPrototypeOf(value), depth + 1);
    }
  };
  const visitChain = (proto: unknown, depth: number): void => {
    try {
      for (
        let prototype = proto, hops = 0;
        prototype && hops < MAX_PROTOTYPE_CHAIN_HOPS;
        prototype = Object.getPrototypeOf(prototype), hops++
      ) {
        visit(prototype, depth, true);
      }
    } catch {}
  };
  for (const root of roots) {
    visit(root, 0, false);
    try {
      visitChain(Object.getPrototypeOf(root), 0);
    } catch {}
  }
}
