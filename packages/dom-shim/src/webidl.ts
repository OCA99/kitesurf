// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// Finalizes shim interface names, prototype chains, descriptors, and receiver-brand checks.

import type { WebIdlRuntimeInterface } from "./idl/model.js";
import { WEBIDL_RUNTIME } from "./idl/runtime.generated.js";

// A class or interface object: a constructor, so its prototype is an object.
type InterfaceObject = Function & { readonly prototype: object };
export interface InterfaceMeta {
  name: string;
  length?: number;
  constants?: Record<string, number | boolean>;
  methodLengths?: Record<string, number>;
  staticMethodLengths?: Record<string, number>;
  brandOps?: boolean;
  brandAttrs?: boolean;
  brandDuck?: boolean;
  parent?: InterfaceObject;
  strictInstance?: boolean;
  promiseOps?: string[];
}

export const BRAND_WRAPPED = Symbol("ks-brand-wrapped");

export function markBrandWrapped(fn: object): void {
  Reflect.set(fn, BRAND_WRAPPED, true);
}

function isBrandWrapped(fn: object): boolean {
  return Reflect.get(fn, BRAND_WRAPPED) === true;
}

const FINALIZED_NAME = Symbol("ks-finalized-name");

const isProtoOf = Object.prototype.isPrototypeOf;
const hasOwn = Object.prototype.hasOwnProperty;

function makeBrandCheck(proto: object, duck: boolean | undefined): (v: unknown) => boolean {
  // isPrototypeOf answers false for a primitive, so `v != null` keeps
  // the result and gives the call its Object.
  if (!duck) return (v) => v != null && isProtoOf.call(proto, v);
  return (v) =>
    (v != null && isProtoOf.call(proto, v)) ||
    (v !== null &&
      typeof v === "object" &&
      !hasOwn.call(v, "constructor") &&
      typeof Reflect.get(v, "nodeType") === "number");
}

function defineLength(fn: Function, value: number, checked = false): void {
  const desc: PropertyDescriptor = {
    value,
    writable: false,
    enumerable: false,
    configurable: true,
  };
  if (checked) redefine(fn, "length", desc);
  else Object.defineProperty(fn, "length", desc);
}

export const BRANDED_NODE = { brandOps: true, brandDuck: true, brandAttrs: true } as const;

function invokeOp(
  fn: Function,
  required: number | undefined,
  check: (v: unknown) => boolean,
  promiseReturning: boolean | undefined,
  receiver: unknown,
  args: IArguments,
): unknown {
  if (!check(receiver)) {
    const err = new TypeError("Illegal invocation");
    if (promiseReturning) return Promise.reject(err);
    throw err;
  }
  if (required !== undefined && args.length < required) {
    const err = new TypeError(
      `Failed to execute '${fn.name}': ${required} argument` +
        (required === 1 ? "" : "s") +
        ` required, but only ${args.length} present.`,
    );
    if (promiseReturning) return Promise.reject(err);
    throw err;
  }
  const result: unknown = fn.apply(receiver, args);
  return result;
}

function makeOpWrapper(
  expectedLen: number,
  fn: Function,
  required: number | undefined,
  check: (v: unknown) => boolean,
  promiseReturning?: boolean,
): Function {
  // Match common WebIDL arities directly so V8 skips defineProperty(wrapped, "length").
  switch (expectedLen) {
    case 0:
      return function (this: unknown) {
        // eslint-disable-next-line prefer-rest-params
        return invokeOp(fn, required, check, promiseReturning, this, arguments);
      };
    case 1:
      return function (this: unknown, _a: unknown) {
        // eslint-disable-next-line prefer-rest-params
        return invokeOp(fn, required, check, promiseReturning, this, arguments);
      };
    case 2:
      return function (this: unknown, _a: unknown, _b: unknown) {
        // eslint-disable-next-line prefer-rest-params
        return invokeOp(fn, required, check, promiseReturning, this, arguments);
      };
    case 3:
      return function (this: unknown, _a: unknown, _b: unknown, _c: unknown) {
        // eslint-disable-next-line prefer-rest-params
        return invokeOp(fn, required, check, promiseReturning, this, arguments);
      };
    default:
      return function (this: unknown) {
        // eslint-disable-next-line prefer-rest-params
        return invokeOp(fn, required, check, promiseReturning, this, arguments);
      };
  }
}

function brandWrapOp(
  fn: Function,
  required: number | undefined,
  check: (v: unknown) => boolean,
  promiseReturning?: boolean,
): Function {
  if (isBrandWrapped(fn)) return fn;
  const expectedLen = required !== undefined ? required : fn.length;
  const wrapped = makeOpWrapper(expectedLen, fn, required, check, promiseReturning);
  Object.defineProperty(wrapped, "name", {
    value: fn.name,
    writable: false,
    enumerable: false,
    configurable: true,
  });
  if (wrapped.length !== expectedLen) {
    defineLength(wrapped, expectedLen);
  }
  markBrandWrapped(wrapped);
  return wrapped;
}

function brandWrapAccessor(
  fn: Function,
  name: string,
  check: (v: unknown) => boolean,
  isSetter: boolean,
): (this: unknown, v?: unknown) => unknown {
  const expectedLen = fn.length;
  const wrapped: (this: unknown, v?: unknown) => unknown = isSetter
    ? function (this: unknown, v: unknown) {
        if (!check(this)) throw new TypeError("Illegal invocation");
        const result: unknown = fn.call(this, v);
        return result;
      }
    : function (this: unknown) {
        if (!check(this)) throw new TypeError("Illegal invocation");
        const result: unknown = fn.call(this);
        return result;
      };
  Object.defineProperty(wrapped, "name", {
    value: name,
    writable: false,
    enumerable: false,
    configurable: true,
  });
  if (wrapped.length !== expectedLen) {
    defineLength(wrapped, expectedLen);
  }
  markBrandWrapped(wrapped);
  return wrapped;
}

function redefine(obj: object, key: PropertyKey, desc: PropertyDescriptor): void {
  const cur = Object.getOwnPropertyDescriptor(obj, key);
  if (cur && !cur.configurable) return;
  Object.defineProperty(obj, key, desc);
}

/** Applies pinned WebIDL names, prototype links, descriptors, and receiver checks to a class. */
export function finalizeInterface(C: InterfaceObject, meta: InterfaceMeta): void {
  const proto = C.prototype;
  const prior: unknown = Object.prototype.hasOwnProperty.call(C, FINALIZED_NAME)
    ? Reflect.get(C, FINALIZED_NAME)
    : undefined;
  if (prior !== undefined && prior !== meta.name) return;
  if (prior === undefined) {
    Object.defineProperty(C, FINALIZED_NAME, {
      value: meta.name,
      writable: false,
      enumerable: false,
      configurable: true,
    });
  }
  if (meta.parent) {
    if (Object.getPrototypeOf(C) !== meta.parent) {
      Object.setPrototypeOf(C, meta.parent);
    }
    if (Object.getPrototypeOf(proto) !== meta.parent.prototype) {
      Object.setPrototypeOf(proto, meta.parent.prototype);
    }
  }
  if (
    (meta.parent || meta.strictInstance) &&
    !Object.prototype.hasOwnProperty.call(C, Symbol.hasInstance)
  ) {
    Object.defineProperty(C, Symbol.hasInstance, {
      value: (v: unknown) => v != null && proto.isPrototypeOf(v),
      writable: false,
      enumerable: false,
      configurable: true,
    });
  }
  if (C.name !== meta.name) {
    redefine(C, "name", {
      value: meta.name,
      writable: false,
      enumerable: false,
      configurable: true,
    });
  }
  if (meta.length !== undefined && C.length !== meta.length) {
    defineLength(C, meta.length, true);
  }
  const check = makeBrandCheck(proto, meta.brandDuck);
  const methodLengths = meta.methodLengths;
  const promiseOps = meta.promiseOps && meta.promiseOps.length > 0 ? meta.promiseOps : undefined;
  let protoUpdates: PropertyDescriptorMap | null = null;
  for (const key of Object.getOwnPropertyNames(proto)) {
    if (key === "constructor" || key.startsWith("_")) continue;
    const d = Object.getOwnPropertyDescriptor(proto, key);
    if (!d) continue;
    const ml =
      methodLengths !== undefined && hasOwn.call(methodLengths, key)
        ? methodLengths[key]
        : undefined;
    if (!d.configurable) {
      if (typeof d.value === "function" && ml !== undefined && d.value.length !== ml) {
        defineLength(d.value, ml, true);
      }
      continue;
    }
    let changed = !d.enumerable;
    d.enumerable = true;
    if (typeof d.value === "function") {
      if (meta.brandOps && !isBrandWrapped(d.value)) {
        d.value = brandWrapOp(d.value, ml, check, promiseOps ? promiseOps.includes(key) : false);
        changed = true;
      } else if (ml !== undefined && d.value.length !== ml) {
        defineLength(d.value, ml, true);
      }
    }
    if (meta.brandAttrs) {
      if (d.get && !isBrandWrapped(d.get)) {
        d.get = brandWrapAccessor(d.get, `get ${key}`, check, false);
        changed = true;
      }
      if (d.set && !isBrandWrapped(d.set)) {
        d.set = brandWrapAccessor(d.set, `set ${key}`, check, true);
        changed = true;
      }
    }
    if (changed) {
      if (!protoUpdates) protoUpdates = Object.create(null) as PropertyDescriptorMap;
      protoUpdates[key] = d;
    }
  }
  if (protoUpdates) Object.defineProperties(proto, protoUpdates);
  redefine(proto, Symbol.toStringTag, {
    value: meta.name,
    writable: false,
    enumerable: false,
    configurable: true,
  });
  if (meta.constants) {
    for (const k of Object.keys(meta.constants)) {
      const desc: PropertyDescriptor = {
        value: meta.constants[k],
        writable: false,
        enumerable: true,
        configurable: false,
      };
      redefine(C, k, desc);
      redefine(proto, k, desc);
    }
  }
  const it = Object.getOwnPropertyDescriptor(proto, Symbol.iterator);
  if (it && it.enumerable && it.configurable) {
    it.enumerable = false;
    Object.defineProperty(proto, Symbol.iterator, it);
  }
  if (meta.staticMethodLengths) {
    for (const name of Object.keys(meta.staticMethodLengths)) {
      const d = Object.getOwnPropertyDescriptor(C, name);
      if (!d || typeof d.value !== "function" || !d.configurable) continue;
      const expectedLen = meta.staticMethodLengths[name];
      if (!isBrandWrapped(d.value)) {
        d.value = brandWrapOp(d.value, expectedLen, () => true, false);
      } else if (d.value.length !== expectedLen) {
        defineLength(d.value, expectedLen, true);
      }
      d.enumerable = true;
      Object.defineProperty(C, name, d);
    }
  }
}

export type IdlInterfaceName = keyof typeof WEBIDL_RUNTIME;

export function idlInterfaceMeta(
  name: IdlInterfaceName,
  extra: Omit<Partial<InterfaceMeta>, "name"> = {},
): InterfaceMeta {
  const chain: WebIdlRuntimeInterface[] = [];
  for (let n: string | undefined = name; n !== undefined && hasOwn.call(WEBIDL_RUNTIME, n);) {
    const entry: WebIdlRuntimeInterface = WEBIDL_RUNTIME[n as IdlInterfaceName];
    chain.unshift(entry);
    n = entry.parent;
  }
  const own: WebIdlRuntimeInterface = WEBIDL_RUNTIME[name];
  const methodLengths: Record<string, number> = {};
  const promiseOps = new Set<string>(extra.promiseOps);
  for (const entry of chain) {
    Object.assign(methodLengths, entry.methodLengths);
    for (const op of entry.promiseOps ?? []) promiseOps.add(op);
  }
  Object.assign(methodLengths, extra.methodLengths);
  return {
    length: own.length,
    ...extra,
    name,
    constants: { ...own.constants, ...extra.constants },
    methodLengths,
    staticMethodLengths: { ...own.staticMethodLengths, ...extra.staticMethodLengths },
    promiseOps: [...promiseOps],
  };
}

interface GeneratedInterfaceMeta {
  readonly name: string;
  readonly parent?: string;
  readonly length: number;
  readonly constructible: boolean;
  readonly methodLengths: Readonly<Record<string, number>>;
  readonly staticMethodLengths: Readonly<Record<string, number>>;
  readonly iterable?: "pair" | "value" | null;
}

function generatedInterfaceObject(
  implementation: InterfaceObject,
  constructible: boolean,
): InterfaceObject {
  const exposed = function (this: unknown) {
    if (!constructible || !new.target) throw new TypeError("Illegal constructor");
    const instance: unknown = Reflect.construct(implementation, Array.from(arguments), new.target);
    return instance;
  };
  for (const key of Reflect.ownKeys(implementation)) {
    if (key === "name" || key === "length" || key === "prototype") continue;
    const descriptor = Object.getOwnPropertyDescriptor(implementation, key);
    if (descriptor) Object.defineProperty(exposed, key, descriptor);
  }
  Object.defineProperty(exposed, "prototype", {
    value: implementation.prototype,
    writable: false,
    enumerable: false,
    configurable: false,
  });
  Object.defineProperty(implementation.prototype, "constructor", {
    value: exposed,
    writable: true,
    enumerable: false,
    configurable: true,
  });
  return exposed;
}

export function finalizeGeneratedInterfaces(
  globals: Record<string, unknown>,
  interfaces: readonly GeneratedInterfaceMeta[],
): void {
  for (const meta of interfaces) {
    const implementation = globals[meta.name];
    if (typeof implementation !== "function" || !implementation.prototype) continue;
    globals[meta.name] = generatedInterfaceObject(implementation, meta.constructible);
  }
  for (const meta of interfaces) {
    const C = globals[meta.name];
    if (typeof C !== "function" || !C.prototype) continue;
    const parent = meta.parent ? globals[meta.parent] : undefined;
    finalizeInterface(C, {
      name: meta.name,
      length: meta.length,
      ...(typeof parent === "function" ? { parent } : {}),
      methodLengths: { ...meta.methodLengths },
      staticMethodLengths: { ...meta.staticMethodLengths },
      brandOps: true,
      brandAttrs: true,
    });
  }
  const byName = new Map(interfaces.map((meta) => [meta.name, meta]));
  for (const meta of interfaces) {
    const C = globals[meta.name];
    if (typeof C !== "function" || !C.prototype) continue;
    let parent = meta.parent ? byName.get(meta.parent) : undefined;
    while (parent) {
      const parentInterface = globals[parent.name];
      for (const name of Object.keys(parent.staticMethodLengths)) {
        if (hasOwn.call(C, name)) continue;
        // getOwnPropertyDescriptor's own TypeError for a missing parent.
        if (parentInterface == null)
          throw new TypeError("Cannot convert undefined or null to object");
        const descriptor = Object.getOwnPropertyDescriptor(Object(parentInterface), name);
        if (descriptor) Object.defineProperty(C, name, descriptor);
      }
      parent = parent.parent ? byName.get(parent.parent) : undefined;
    }
    if (meta.iterable === "pair") {
      Object.defineProperty(C.prototype, Symbol.iterator, {
        value: C.prototype.entries,
        writable: true,
        enumerable: false,
        configurable: true,
      });
    } else if (meta.iterable === "value") {
      for (const name of ["entries", "keys", "values", "forEach"] as const) {
        Object.defineProperty(C.prototype, name, {
          value: Array.prototype[name],
          writable: true,
          enumerable: true,
          configurable: true,
        });
      }
      Object.defineProperty(C.prototype, Symbol.iterator, {
        value: Array.prototype[Symbol.iterator],
        writable: true,
        enumerable: false,
        configurable: true,
      });
    }
  }
}

export const CHILD_NODE_METHODS: readonly string[] = ["before", "after", "replaceWith", "remove"];
export const PARENT_NODE_METHODS: readonly string[] = ["append", "prepend", "replaceChildren"];

/** Copies mixin descriptors from a shared prototype onto an interface as own properties. */
export function installAsOwn(
  target: { readonly prototype: object } | null | undefined,
  sourceProto: object | null | undefined,
  names: readonly string[],
): void {
  if (!target || !target.prototype || !sourceProto) return;
  for (const name of names) {
    if (Object.prototype.hasOwnProperty.call(target.prototype, name)) {
      const existing = Object.getOwnPropertyDescriptor(target.prototype, name);
      if (existing && existing.enumerable === false && existing.configurable !== false) {
        try {
          Object.defineProperty(target.prototype, name, { ...existing, enumerable: true });
        } catch {}
      }
      continue;
    }
    const desc = Object.getOwnPropertyDescriptor(sourceProto, name);
    if (!desc) continue;
    try {
      const newDesc: PropertyDescriptor = {
        configurable: true,
        enumerable: true,
      };
      if (desc.get || desc.set) {
        newDesc.get = desc.get;
        newDesc.set = desc.set;
      } else {
        newDesc.value = desc.value;
        newDesc.writable = true;
      }
      Object.defineProperty(target.prototype, name, newDesc);
    } catch {}
  }
}
