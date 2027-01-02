import {
  type Call,
  DurableFn,
  Fn,
  functionMarker,
  Getter,
  HostWork,
  Namespace,
  promiseControllers,
  type Snapshot,
} from "./contract.js"
import type { HostTarget } from "../host.js"
import { checkSignalExpired, watchSignalTree } from "../stdlib/abort.js"
import { BufferObj } from "../stdlib/buffer.js"
import { StreamingResponse } from "../streaming-response.js"
import { errorMessage, errorType } from "./errors.js"
import type { Interpreter } from "./interpreter.js"
import { createErrorValue } from "./intrinsics.js"
import { member } from "./intrinsic-names.js"
import { DEFAULT_VALUE_DEPTH, MAX_ARRAY_LENGTH } from "./limits.js"
import { AsyncIteratorSymbol, HostFailure, PendingThrow, rangeError, Throw, typeError } from "./model.js"
import { native } from "./native.js"
import {
  AbortSignalObj,
  define,
  defineAccessorHalf,
  get,
  has,
  hasPrototype,
  hidden,
  keys,
  reads,
  Arr,
  ArrayBufferObj,
  Bytes,
  type HostTypedArray,
  hostKind,
  typedArray,
  typedArrayTag,
  Callable,
  DateObj,
  ErrorObj,
  HeadersObj,
  HostNamespace,
  MapObj,
  Native,
  Obj,
  OMITTED,
  PromiseObj,
  RegExpObj,
  SetObj,
  URLObj,
  URLSearchParamsObj,
  coerceToString,
  type Value,
  lookup,
  type Slot,
} from "./objects.js"
import { describeValue, isOpaque, typeofValue } from "./references.js"
import type { Translate } from "../runtime.js"
import { Interruption } from "./signals.js"
import { type HostOrigin, SnapshotError } from "../snapshot/codec.js"

/**
 * Where a value crossing from the host is: among the run's host globals, at `global` (so a function there can be found
 * again on resume), or inside a value a host function with `snapshot` hooks returned (`within`), at `path`
 * (undefined inside a Map or a Set, where no path leads).
 */
type Place = {
  readonly global?: ReadonlyArray<string> | undefined
  readonly within?: Within | undefined
  /** Whether it is among the globals at all, even where no path of names leads: inside an array, a Map or a Set. */
  readonly installed?: boolean | undefined
}

type Within = {
  readonly owner: string
  readonly root: object
  readonly path: ReadonlyArray<string | number> | undefined
}

/**
 * The global bindings of one run's host globals (see `Host`), and the bridge its calls cross (`ctx.hosts`).
 * Everything crossing the boundary is converted: plain data and built-in wrappers are copied, a host function becomes
 * a program function whose calls cross the same way, a namespace becomes a path the program reads into, and a host
 * Promise or `HostWork` becomes a program promise.
 */
// A synchronous call's signal: its pending work, if any, runs later under the driver's own.

// What a host response offers that needs a Blob, FormData or WritableStream, none of which this runtime has.
const unsupported = (name: string) => (): never => {
  throw new TypeError(`${name} is not supported in this runtime; read the body with bytes(), text() or arrayBuffer().`)
}

type HeldResponse = { readonly label: string; readonly live: () => boolean }

const setterOnly = (slot: Slot): boolean => !("value" in slot) && slot.get === undefined

// Intrinsic brand checks, captured once: each reads an internal slot, so a forged prototype or Proxy cannot pose as a
// built-in, and an overridden own property or iterator on the instance is never run.
const dateGetTime = Date.prototype.getTime
const regexpSource = Object.getOwnPropertyDescriptor(RegExp.prototype, "source")!.get!
const regexpFlagGetters: ReadonlyArray<readonly [string, () => unknown]> = [
  ["d", Object.getOwnPropertyDescriptor(RegExp.prototype, "hasIndices")!.get!],
  ["g", Object.getOwnPropertyDescriptor(RegExp.prototype, "global")!.get!],
  ["i", Object.getOwnPropertyDescriptor(RegExp.prototype, "ignoreCase")!.get!],
  ["m", Object.getOwnPropertyDescriptor(RegExp.prototype, "multiline")!.get!],
  ["s", Object.getOwnPropertyDescriptor(RegExp.prototype, "dotAll")!.get!],
  ["u", Object.getOwnPropertyDescriptor(RegExp.prototype, "unicode")!.get!],
  ["v", Object.getOwnPropertyDescriptor(RegExp.prototype, "unicodeSets")!.get!],
  ["y", Object.getOwnPropertyDescriptor(RegExp.prototype, "sticky")!.get!],
]
const arrayBufferByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, "byteLength")!.get!
const urlHref = Object.getOwnPropertyDescriptor(URL.prototype, "href")!.get!
const urlSearchParamsEntries = URLSearchParams.prototype.entries
const headersEntries = Headers.prototype.entries
const domExceptionName =
  typeof DOMException !== "undefined" ? Object.getOwnPropertyDescriptor(DOMException.prototype, "name")?.get : undefined
const domExceptionMessage =
  typeof DOMException !== "undefined"
    ? Object.getOwnPropertyDescriptor(DOMException.prototype, "message")?.get
    : undefined
const mapEntries = Map.prototype.entries
const setValues = Set.prototype.values
const objectToString = Object.prototype.toString
const promiseThen = Promise.prototype.then
const noop = () => {}
const errorIsError =
  typeof (Error as { isError?: unknown }).isError === "function"
    ? (Error as unknown as { isError: (value: unknown) => boolean }).isError
    : undefined

// A bounded prototype walk rather than `instanceof`: a Proxy whose `getPrototypeOf` trap returns itself would make
// `instanceof` loop forever, while this stops after a fixed bound and treats the value as not matching.
const instanceOf = <T>(value: unknown, ctor: { readonly prototype: T }): value is T => {
  if ((typeof value !== "object" && typeof value !== "function") || value === null) return false
  try {
    const target = ctor.prototype
    let at: object | null = Object.getPrototypeOf(value)
    for (let steps = 0; at !== null && steps < 64; steps += 1) {
      if (at === target) return true
      at = Object.getPrototypeOf(at)
    }
    return false
  } catch {
    return false
  }
}

const isPromise = (value: unknown): value is Promise<unknown> => {
  if (!instanceOf(value, Promise)) return false
  try {
    promiseThen.call(value, noop, noop)
    return true
  } catch {
    return false
  }
}

const isError = (value: unknown): value is Error => {
  if (errorIsError !== undefined) {
    try {
      if (errorIsError(value)) return true
    } catch {
      // Fall through to instanceof.
    }
  }
  return instanceOf(value, Error)
}

// A class, built-in or WebIDL prototype has its own constructor whose prototype points back at it. This finds a
// prototype with that structural link (its own `constructor` is a function whose `prototype` is the value), covering
// built-ins this runtime has no special handling for; it does not find a prototype without that link.
const isPrototypeObject = (value: unknown): boolean => {
  if (typeof value !== "function" && (typeof value !== "object" || value === null)) return false
  try {
    const desc = Object.getOwnPropertyDescriptor(value as object, "constructor")
    return desc !== undefined && "value" in desc && typeof desc.value === "function" && desc.value.prototype === value
  } catch {
    return false
  }
}

const tryBrand = <T>(read: () => T): T | undefined => {
  try {
    return read()
  } catch (reason) {
    // Any read failure (a TypeError from a missing internal slot, a trap's error, or a lazy Node iterator brand
    // check) means the value is not of the brand being tried; only a pending program throw must keep propagating.
    if (instanceOf(reason, PendingThrow)) throw reason
    return undefined
  }
}

const hostRead = <T>(label: string, read: () => T): T => {
  try {
    return read()
  } catch (reason) {
    if (instanceOf(reason, PendingThrow)) throw reason
    throw typeError(`${label} produced an object that could not be read.`)
  }
}

const hostOwnKeys = (value: object): Array<string> => {
  try {
    return Object.keys(value)
  } catch {
    return []
  }
}

const hostHas = (value: object, key: string): boolean => {
  try {
    return key in value
  } catch {
    return false
  }
}

const safeErrorType = (error: Error): ReturnType<typeof errorType> => {
  try {
    return errorType(error)
  } catch {
    return "Error"
  }
}

const safeErrorMessage = (error: Error): string => {
  try {
    return errorMessage(error)
  } catch {
    return ""
  }
}

export const hostGlobals = <R>(
  ctx: Interpreter<R>,
  globals: Readonly<Record<string, unknown>>,
  translate: Required<Translate> = { functions: "error", promises: "error", arrayBuffers: "bytes" },
  adapt?: (value: unknown, call: Call) => unknown,
  // The runtime's `limits.maxValueDepth`.
  maxDepth = DEFAULT_VALUE_DEPTH,
): ReadonlyArray<readonly [string, Value]> => {
  // A plain host function is called like a `sync` host function that takes functions.
  const plain = (value: Function) =>
    new Fn(
      adapt === undefined ? (args) => value(...args) : (args, call) => adapt(value(...args), call),
      "sync",
      false,
      undefined,
      false,
      true,
    )
  const builtins = ctx.builtins
  // The `snapshot` hooks of the host functions among the globals that have them, by label.
  const owners = new Map<string, Snapshot>()
  const shape: Array<string> = []
  // The program functions wrapping functions inside values a hooked host function returned, by where they came from.
  const origins = new WeakMap<object, HostOrigin>()
  // The host function behind each function inside a result, so passing it back to a host function that takes
  // functions hands the host its own function. The functions among the globals are left out: whatever the host runs
  // around their calls (permission checks, say) runs when the program calls them, and the host could call one
  // without it.
  const hosted = new WeakMap<object, Function>()
  // Rebuilds the program-side native for a result function kept in `hosted` (such as `body.getReader`) if a host
  // returns it back to the program, keeping its cached `closed` getter.
  const nativeFor = new WeakMap<Function, () => Native>()
  // The streaming response behind each program function made for one and each host function its own functions return,
  // so a suspend whose state reaches any of them knows the program still holds the response.
  const heldBy = new WeakMap<Obj, HeldResponse>()
  const responseOf = new WeakMap<Function, HeldResponse>()
  // Linked host AbortControllers for program AbortSignals that crossed via `toHost` (and the reverse map so snapshots
  // can save and reconnect host AbortSignals stored inside `HostCall.args`).
  const signalControllers = new WeakMap<AbortSignalObj, AbortController>()
  const signalOf = new WeakMap<AbortSignal, AbortSignalObj>()

  const convertAbortReason = (reason: Value): unknown => {
    if (reason === undefined) return undefined
    const outerMissing = reads.missing
    reads.missing = undefined
    reads.depth++
    try {
      const copied = crossing(() => toHost(reason, "AbortSignal.reason", 0, new Set(), undefined, undefined))
      if (reads.missing !== undefined || copied === left || copied === OMITTED) return undefined
      return copied
    } finally {
      reads.depth--
      reads.missing = outerMissing
    }
  }

  const abortHostSignal = (signal: AbortSignalObj): void => {
    const controller = signalControllers.get(signal)
    if (controller === undefined || controller.signal.aborted) return
    controller.abort(convertAbortReason(signal.reason))
  }

  const ensureHostSignal = (signal: AbortSignalObj): AbortController => {
    const existing = signalControllers.get(signal)
    if (existing !== undefined) return existing
    const controller = new AbortController()
    signalControllers.set(signal, controller)
    signalOf.set(controller.signal, signal)
    return controller
  }

  const toHostSignal = (signal: AbortSignalObj): AbortSignal => {
    const controller = ensureHostSignal(signal)
    if (checkSignalExpired(ctx, signal)) {
      if (!controller.signal.aborted) controller.abort(convertAbortReason(signal.reason))
    } else {
      watchSignalTree(ctx, signal)
    }
    return controller.signal
  }

  // With `waiting`, a promise that hasn't fulfilled goes there instead, and the copy is to be made again once it settles.
  // `back` collects the host functions that cross back; without it they are treated like any function.
  const toHost = (
    value: Value,
    label: string,
    depth: number,
    seen: Set<object>,
    waiting: Array<PromiseObj> | undefined,
    back: Array<Function> | undefined,
  ): unknown => {
    if (depth > maxDepth) throw typeError(`${label} exceeds the maximum value depth of ${maxDepth}.`)
    if (isPrimitive(value)) return value
    const host = value instanceof Obj ? hosted.get(value) : undefined
    if (back !== undefined && host !== undefined) {
      back.push(host)
      return host
    }
    if (translate.functions !== "error" && typeofValue(value) === "function") {
      if (translate.functions === "mark") return functionMarker
      // A namespace path has no text of its own, so `"source"` leaves it out as `"drop"` does.
      return translate.functions === "source" && value instanceof Callable ? value.source() : OMITTED
    }
    if (seen.has(value as object)) throw typeError(`${label} contains a circular value.`)
    if (waiting !== undefined && value instanceof PromiseObj) {
      if (value.state !== "fulfilled") {
        waiting.push(value)
        return undefined
      }
      seen.add(value)
      const copied = toHost(value.result as Value, label, depth + 1, seen, waiting, back)
      seen.delete(value)
      return copied
    }
    if (value instanceof AbortSignalObj) return toHostSignal(value)
    if (!(value instanceof Obj) || isOpaque(value)) {
      throw typeError(`${label} contains ${describeValue(value)}, which cannot be passed to the host.`)
    }
    if (translate.arrayBuffers === "preserve" && value instanceof ArrayBufferObj) return value.data.slice(0)
    seen.add(value)
    const next = (item: Value) => {
      const copied = toHost(item, label, depth + 1, seen, waiting, back)
      return copied === OMITTED && (value instanceof MapObj || value instanceof SetObj) ? undefined : copied
    }
    if (value instanceof ErrorObj) {
      const name = coerceToString(get(value, "name"))
      const message = get(value, "message")
      const text = message === undefined ? "" : coerceToString(message)
      const isDom = typeof DOMException !== "undefined" && hasPrototype(value, builtins.DOMException)
      const copied =
        name === "AggregateError"
          ? new AggregateError([], text)
          : isDom
            ? new DOMException(text, name)
            : new (hostErrors.get(name) ?? Error)(text)
      for (const key of new Set(["cause", ...keys(value)])) {
        if (uncrossed.has(key) || (isDom && key === "name") || !has(value, key) || setterOnly(lookup(value, key)!)) {
          continue
        }
        const item = crossing(() => next(get(value, key)))
        if (item === left || item === OMITTED) continue
        Object.defineProperty(copied, key, {
          value: item,
          writable: true,
          configurable: true,
          enumerable: key !== "cause",
        })
      }
      seen.delete(value)
      return copied
    }
    const copied = value.toHost(next)
    if (value instanceof Arr && Array.isArray(copied)) {
      const raw = get(value, "raw")
      if (raw instanceof Arr) Object.defineProperty(copied, "raw", { value: raw.toHost(next) })
    }
    seen.delete(value)
    return copied
  }

  // A live response's state, read through a host function: the one kind of accessor made after the intrinsics.
  const hostGetter = (name: string, read: () => boolean) =>
    native(builtins, { runtime: "host", name: `get ${name}`, call: () => read() })

  const copyDate = (time: number): Value => new DateObj(builtins.Date, time)
  const copyRegExp = (source: string, flags: string): Value => new RegExpObj(builtins.RegExp, source, flags)
  const copyArrayBuffer = (value: ArrayBuffer): Value => {
    let view: Uint8Array
    try {
      view = new Uint8Array(value)
    } catch (reason) {
      if (instanceOf(reason, TypeError)) throw typeError(reason.message)
      throw reason
    }
    const bytes = new Bytes(builtins.Uint8Array, new Uint8Array(view))
    return translate.arrayBuffers === "preserve" ? bytes.bufferObj(builtins) : bytes
  }
  const copyURL = (href: string): Value => new URLObj(builtins.URL, builtins.URLSearchParams, new URL(href))
  const copyURLSearchParams = (entries: Iterable<readonly [string, string]>): Value => {
    const copy = new URLSearchParams()
    for (const [key, item] of entries) copy.append(key, item)
    return new URLSearchParamsObj(builtins.URLSearchParams, copy)
  }
  const copyHeaders = (entries: Iterable<readonly [string, string]>): Value => {
    const copy = new Headers()
    for (const [key, item] of entries) copy.append(key, item)
    return new HeadersObj(builtins.Headers, copy)
  }
  const copyMap = (
    value: object,
    label: string,
    entries: Iterable<readonly [unknown, unknown]>,
    next: (item: unknown, path: string, key?: string | number) => Value,
    seen: Set<object>,
  ): Value => {
    if (seen.has(value)) throw typeError(`${label} produced a circular value.`)
    seen.add(value)
    try {
      const wrapped = new MapObj(builtins.Map)
      for (const [key, item] of entries) wrapped.map.set(next(key, label), next(item, label))
      return wrapped
    } finally {
      seen.delete(value)
    }
  }
  const copySet = (
    value: object,
    label: string,
    values: Iterable<unknown>,
    next: (item: unknown, path: string, key?: string | number) => Value,
    seen: Set<object>,
  ): Value => {
    if (seen.has(value)) throw typeError(`${label} produced a circular value.`)
    seen.add(value)
    try {
      const wrapped = new SetObj(builtins.Set)
      for (const item of values) wrapped.set.add(next(item, label))
      return wrapped
    } finally {
      seen.delete(value)
    }
  }

  // Plain arrays and records, the usual tool result, copied without the checks for the host kinds that need them.
  const copyPlain = (value: unknown, label: string, depth: number, seen: Set<object>): Value | typeof NOT_PLAIN => {
    try {
      // A primitive one level down is taken as is unless it is past the depth limit, which `fromHost` reports.
      const shallow = depth < maxDepth
      if (Array.isArray(value)) {
        if (Object.getPrototypeOf(value) !== Array.prototype) return NOT_PLAIN
        if (seen.has(value)) throw typeError(`${label} produced a circular value.`)
        seen.add(value)
        try {
          const length = value.length
          if (length > MAX_ARRAY_LENGTH) {
            throw rangeError(`${label} produced an array of ${length} items; at most ${MAX_ARRAY_LENGTH} can cross.`)
          }
          const items: Array<Value> = []
          for (let index = 0; index < length; index += 1) {
            if (!(index in value)) continue
            const item = value[index]
            items[index] = shallow && isPrimitive(item) ? item : fromHost(item, `${label}[${index}]`, depth + 1, seen)
          }
          items.length = length
          return new Arr(builtins.Array, items)
        } finally {
          seen.delete(value)
        }
      }
      const prototype = Object.getPrototypeOf(value)
      if (prototype !== Object.prototype && prototype !== null) return NOT_PLAIN
      // Typed arrays, StreamingResponse, Date, RegExp and Error re-prototyped as plain objects keep their internal
      // brand; skip the fast path so brand checks see them.
      if (
        ArrayBuffer.isView(value) ||
        StreamingResponse.is(value) ||
        Symbol.toStringTag in (value as object) ||
        objectToString.call(value) !== "[object Object]"
      )
        return NOT_PLAIN
      if (seen.has(value as object)) throw typeError(`${label} produced a circular value.`)
      seen.add(value as object)
      try {
        const copied = new Obj(builtins.Object)
        for (const key in value as object) {
          if (!Object.hasOwn(value as object, key)) continue
          const item = (value as Record<string, unknown>)[key]
          if (instanceOf(item, Getter)) {
            const propLabel = `${label}.${key}`
            const made = wrap(item.fn, propLabel, { label: propLabel, path: undefined, owner: undefined }, undefined, undefined, `get ${key}`)
            defineAccessorHalf(copied, key, "get", made, item.enumerable)
            continue
          }
          // A fresh ordinary object: defining a key is adding its default data slot.
          copied.props.set(key, {
            value: shallow && isPrimitive(item) ? item : fromHost(item, `${label}.${key}`, depth + 1, seen),
            writable: true,
            enumerable: true,
            configurable: true,
          })
        }
        return copied
      } finally {
        seen.delete(value as object)
      }
    } catch (reason) {
      if (instanceOf(reason, PendingThrow)) throw reason
      throw typeError(`${label} produced an object that could not be read.`)
    }
  }

  const fromHost = (value: unknown, label: string, depth = 0, seen = new Set<object>(), place: Place = {}): Value => {
    if (depth > maxDepth) throw typeError(`${label} exceeds the maximum value depth of ${maxDepth}.`)
    if (isPrimitive(value)) return value
    // A class, built-in or WebIDL prototype is a type marker, never data the program can hold.
    if (isPrototypeObject(value))
      throw typeError(`${label} produced ${describeHost(value)}, which the program cannot hold.`)
    const next = (item: unknown, path: string, key?: string | number) =>
      fromHost(item, path, depth + 1, seen, {
        global: place.global !== undefined && typeof key === "string" ? [...place.global, key] : undefined,
        within: place.within && {
          ...place.within,
          path: key === undefined || place.within.path === undefined ? undefined : [...place.within.path, key],
        },
        installed: place.installed,
      })
    const attachGetter = (target: Obj, key: string, item: Getter<unknown>, propLabel: string) => {
      const globalPath = place.global !== undefined ? [...place.global, key] : undefined
      const within = place.within && {
        ...place.within,
        path: place.within.path === undefined ? undefined : [...place.within.path, key],
      }
      const fn = hostRead(propLabel, () => item.fn)
      const snapshot = hostRead(propLabel, () => fn.snapshot)
      const enumerable = hostRead(propLabel, () => item.enumerable)
      if (globalPath !== undefined && snapshot !== undefined) {
        owners.set(propLabel, snapshot)
        shape.push(`${propLabel} (snapshot hooks)`)
      }
      const owner = snapshot !== undefined && globalPath !== undefined ? propLabel : within?.owner
      const made = wrap(fn, propLabel, { label: propLabel, path: globalPath, owner }, undefined, undefined, `get ${key}`)
      if (within !== undefined && within.path !== undefined) {
        origins.set(made, { owner: within.owner, root: within.root, path: within.path, label: propLabel })
      }
      defineAccessorHalf(target, key, "get", made, enumerable)
    }
    const attachProperties = (target: Obj, source: object, properties: Readonly<Record<string, unknown>>) => {
      const entries = hostRead(label, () => Object.entries(properties))
      if (entries.length === 0) return
      if (seen.has(source) || (properties !== source && seen.has(properties))) {
        throw typeError(`${label} produced a circular value.`)
      }
      seen.add(source)
      if (properties !== source) seen.add(properties)
      try {
        for (const [key, item] of entries) {
          if (instanceOf(item, Getter)) attachGetter(target, key, item, `${label}.${key}`)
          else define(target, key, next(item, `${label}.${key}`, key))
        }
      } finally {
        seen.delete(source)
        if (properties !== source) seen.delete(properties)
      }
    }
    if (place.global !== undefined) {
      if (instanceOf(value, Namespace)) return namespace(value, label, place.global)
      if (instanceOf(value, Fn)) {
        const snapshot = hostRead(label, () => value.snapshot)
        if (snapshot !== undefined) {
          owners.set(label, snapshot)
          shape.push(`${label} (snapshot hooks)`)
        }
      }
    }
    if (instanceOf(value, Getter)) {
      throw typeError(`${label} produced a host getter, which must be a property of an object.`)
    }
    if (instanceOf(value, Fn) || instanceOf(value, DurableFn)) {
      const within = place.within
      const snapshot = instanceOf(value, Fn) ? hostRead(label, () => value.snapshot) : undefined
      const owner = snapshot !== undefined && place.global !== undefined ? label : within?.owner
      const made = wrap(value, label, { label, path: place.global, owner })
      if (within !== undefined && within.path !== undefined) {
        origins.set(made, { owner: within.owner, root: within.root, path: within.path, label })
      }
      const properties = hostRead(label, () => value.properties)
      if (properties !== undefined) attachProperties(made, value, properties)
      return made
    }
    if (typeof value === "function") {
      const within = place.within
      const made =
        nativeFor.get(value)?.() ?? wrap(plain(value), label, { label, path: place.global, owner: within?.owner }, value)
      if (place.installed !== true) hosted.set(made, value)
      const held = responseOf.get(value)
      if (held !== undefined) heldBy.set(made, held)
      if (within !== undefined && within.path !== undefined) {
        origins.set(made, { owner: within.owner, root: within.root, path: within.path, label })
      }
      attachProperties(made, value, value as unknown as Readonly<Record<string, unknown>>)
      return made
    }
    if (
      value !== null &&
      typeof value === "object" &&
      place.global === undefined &&
      place.within === undefined &&
      place.installed === undefined
    ) {
      const plainCopy = copyPlain(value, label, depth, seen)
      if (plainCopy !== NOT_PLAIN) return plainCopy
    }
    const copyPlainObject = (value: object): Value => {
      if (seen.has(value)) throw typeError(`${label} produced a circular value.`)
      seen.add(value)
      try {
        const copied = new Obj(builtins.Object)
        for (const [key, item] of Object.entries(value)) {
          if (instanceOf(item, Getter)) attachGetter(copied, key, item, `${label}.${key}`)
          else define(copied, key, next(item, `${label}.${key}`, key))
        }
        return copied
      } finally {
        seen.delete(value)
      }
    }
    // Nothing a host value hands back is kept: results are read as primitives or copied. Where the value's own
    // method could hand back host storage or an object (`getTime`, `slice`, `map`), its internal data is read.
    // The brand checks below read internal slots, so cross-realm values and re-prototyped built-ins (when not
    // swallowed by the plain-object fast path) still cross, while forged prototypes and Proxies are refused. The whole object path sits inside `hostRead`, so a
    // revoked Proxy, a throwing trap or a throwing getter always becomes a `PendingThrow` that `crossing` strips.
    const fromHostObject = (value: object): Value => {
      const streamed = StreamingResponse.unwrap(value)
      if (streamed !== undefined) {
        const response = streamed.response
        const redirected = streamed.redirected
        const body = response.body
        // Set once the program saw the body end: a body method settled after it could read the body (which some Bun
        // versions leave locked), a read or an iterator's step came back done, or a cancel or an iterator's return went
        // through. Until then the body can still deliver data; one that errored counts as live too.
        let ended = false
        const end = <A>(result: A): A => {
          ended = true
          return result
        }
        const held = body === null ? undefined : { label, live: () => !ended }
        // Ties the functions on what is made for this response to it, so a saved state reaching any of them holds it.
        const hold = <V extends Obj>(made: V): V => {
          if (held === undefined) return made
          for (const slot of made.props.values()) {
            for (const fn of "value" in slot ? [slot.value] : [slot.get, slot.set])
              if (fn instanceof Native) heldBy.set(fn, held)
          }
          return made
        }
        const tie = <F extends Function>(fn: F): F => {
          if (held !== undefined) responseOf.set(fn, held)
          return fn
        }
        const stream = new Obj(builtins.Object)
        if (body) {
          defineAccessorHalf(
            stream,
            "locked",
            "get",
            hostGetter("locked", () => body.locked),
            false,
          )
          define(
            stream,
            "cancel",
            next(async (reason?: unknown) => end(await body.cancel(reason)), `${label}.body.cancel`),
          )
          const attachReader = () => {
            const reader = body.getReader()
            const methods = {
              read: async () => {
                const step = await reader.read()
                return step.done ? end(step) : step
              },
              cancel: async (reason?: unknown) => end(await reader.cancel(reason)),
              releaseLock: () => reader.releaseLock(),
            }
            tie(methods.read)
            tie(methods.cancel)
            tie(methods.releaseLock)
            return { reader, methods }
          }
          // Made here rather than by a host function so the reader can hold `closed`, one promise for every read.
          // Registered in `hosted` so a `takesFunctions` host function can stream the body while still updating `ended`.
          const makeGetReader = () =>
            native(builtins, {
              runtime: "host",
              name: "getReader",
              call: (_, values) => {
                const options = values[0]
                if (options instanceof Obj && get(options, "mode") !== undefined)
                  throw typeError("Only the default stream reader is supported.")
                if (body.locked) throw typeError("ReadableStream is locked.")
                const { reader, methods } = attachReader()
                const made = next(methods, `${label}.body.getReader()`) as Obj
                const watch = plain(() => reader.closed)
                let closed: Value | undefined
                const getter = native(builtins, {
                  runtime: "host",
                  name: "get closed",
                  call: (_, __, site) => {
                    if (closed !== undefined) return closed
                    const got = ctx.vm.hosts.call(
                      watch,
                      [],
                      site,
                      { label: `${label}.body.getReader().closed`, path: undefined, owner: undefined },
                      getter,
                    )
                    if (got instanceof PromiseObj) closed = got
                    return got
                  },
                })
                defineAccessorHalf(made, "closed", "get", getter, false)
                return hold(made)
              },
            })
          const getReader = makeGetReader()
          if (place.installed !== true) {
            const hostGetReader = tie(function getReader(options: unknown = undefined) {
              if (
                ((typeof options === "object" && options !== null) || typeof options === "function") &&
                (options as { readonly mode?: unknown }).mode !== undefined
              )
                throw new TypeError("Only the default stream reader is supported.")
              if (body.locked) throw new TypeError("ReadableStream is locked.")
              const { reader, methods } = attachReader()
              return Object.defineProperty(methods, "closed", {
                get: () => reader.closed,
                configurable: true,
              })
            })
            hosted.set(getReader, hostGetReader)
            nativeFor.set(hostGetReader, makeGetReader)
          }
          define(stream, "getReader", getReader)
          define(stream, "tee", next(unsupported("ReadableStream.tee()"), `${label}.body.tee`))
          define(stream, "pipeThrough", next(unsupported("ReadableStream.pipeThrough()"), `${label}.body.pipeThrough`))
          define(
            stream,
            "pipeTo",
            next(async () => unsupported("ReadableStream.pipeTo()")(), `${label}.body.pipeTo`),
          )
          define(
            stream,
            AsyncIteratorSymbol,
            next(() => {
              const iterator = body.values()
              return {
                next: tie(async () => {
                  const step = await iterator.next()
                  return step.done === true ? end(step) : step
                }),
                return: tie(async () => end(await iterator.return!())),
              }
            }, `${label}.body[Symbol.asyncIterator]`),
          )
        }
        const result = new Obj(builtins.Object)
        for (const key of ["type", "url", "status", "statusText", "ok", "headers"] as const)
          define(result, key, next(response[key], `${label}.${key}`))
        define(result, "redirected", redirected)
        define(result, "body", body ? stream : null)
        defineAccessorHalf(
          result,
          "bodyUsed",
          "get",
          hostGetter("bodyUsed", () => response.bodyUsed),
          false,
        )
        for (const key of ["text", "json", "bytes", "arrayBuffer"] as const)
          define(
            result,
            key,
            next(async () => {
              // A locked body rejects without being read, so the reader holding it keeps the response live.
              const unlocked = response.body?.locked !== true
              try {
                return await response[key]()
              } finally {
                if (unlocked && response.bodyUsed) ended = true
              }
            }, `${label}.${key}`),
          )
        for (const key of ["blob", "formData"] as const)
          define(
            result,
            key,
            next(async () => unsupported(`Response.${key}()`)(), `${label}.${key}`),
          )
        define(
          result,
          "clone",
          next(() => new StreamingResponse(response.clone() as typeof response, redirected), `${label}.clone`),
        )
        hold(stream)
        return hold(result)
      }
      // Tier 1: same-realm built-ins and plain data, checked with no thrown TypeError on the common path.
      if (ArrayBuffer.isView(value)) {
        const tag = typedArrayTag(value)
        if (tag !== undefined) {
          let copy: HostTypedArray
          try {
            // Construct through this realm's constructor from internal slots so forged prototypes/proxies fall through,
            // spoofed properties are ignored, and a current-realm copy owns its buffer.
            copy = new (hostKind(tag))(value as HostTypedArray)
          } catch (reason) {
            if (instanceOf(reason, TypeError)) throw typeError(reason.message)
            throw reason
          }
          if (tag === "Uint8Array" && typeof Buffer !== "undefined" && Buffer.isBuffer(value))
            return new BufferObj(builtins.Buffer, copy as Uint8Array)
          return typedArray(builtins[tag], copy)
        }
      }
      if (instanceOf(value, Date)) {
        const time = tryBrand(() => dateGetTime.call(value))
        if (time !== undefined) return copyDate(time)
      }
      if (instanceOf(value, RegExp)) {
        const source = tryBrand(() => regexpSource.call(value))
        if (typeof source === "string") {
          const flags = tryBrand(() =>
            regexpFlagGetters.map(([flag, getter]) => (getter.call(value) === true ? flag : "")).join(""),
          )
          if (flags !== undefined) return copyRegExp(source, flags)
        }
      }
      if (instanceOf(value, ArrayBuffer)) {
        const byteLength = tryBrand(() => arrayBufferByteLength.call(value))
        if (byteLength !== undefined) return copyArrayBuffer(value as ArrayBuffer)
      }
      const copyError = (prototype: Obj, message: string, domName?: string): Value => {
        if (seen.has(value)) throw typeError(`${label} produced a circular value.`)
        seen.add(value)
        try {
          const copied = createErrorValue(prototype, message)
          if (domName !== undefined) define(copied, "name", domName, hidden)
          const fields = value as unknown as Record<string, unknown>
          for (const key of new Set(["cause", ...hostOwnKeys(value)])) {
            if (uncrossed.has(key) || (domName !== undefined && (key === "name" || key === "code")) || !hostHas(value, key)) {
              continue
            }
            const item = crossing(() => {
              // Read once: a getter could pass the check and then hand back a function.
              const field = hostRead(label, () => fields[key])
              if (typeof field === "function") return left
              return next(field, `${label}.${key}`, key)
            })
            if (item === left) continue
            define(copied, key, item, key === "cause" ? hidden : undefined)
          }
          return copied
        } finally {
          seen.delete(value)
        }
      }
      if (typeof DOMException !== "undefined" && domExceptionName !== undefined && instanceOf(value, DOMException)) {
        const name = tryBrand(() => domExceptionName.call(value))
        const message = tryBrand(() => domExceptionMessage?.call(value))
        if (typeof name === "string" && typeof message === "string") {
          return copyError(builtins.DOMException, message, name)
        }
      }
      if (isError(value)) {
        if (domExceptionName !== undefined) {
          const name = tryBrand(() => domExceptionName.call(value))
          const message = tryBrand(() => domExceptionMessage?.call(value))
          if (typeof name === "string" && typeof message === "string") {
            return copyError(builtins.DOMException, message, name)
          }
        }
        return copyError(builtins[safeErrorType(value)], safeErrorMessage(value))
      }
      if (instanceOf(value, URL)) {
        const href = tryBrand(() => urlHref.call(value))
        if (typeof href === "string") return copyURL(href)
      }
      if (instanceOf(value, URLSearchParams)) {
        // Drain inside tryBrand: iterator brand checks may be lazy until the first step (e.g. Node WebIDL iterators).
        const entries = tryBrand(() => Array.from(urlSearchParamsEntries.call(value)))
        if (entries !== undefined) return copyURLSearchParams(entries)
      }
      if (instanceOf(value, Headers)) {
        // Drain inside tryBrand: Node's Headers.prototype.entries() checks its brand lazily on the first next().
        const entries = tryBrand(() => Array.from(headersEntries.call(value)))
        if (entries !== undefined) return copyHeaders(entries)
      }
      if (instanceOf(value, Map)) {
        const iter = tryBrand(() => mapEntries.call(value))
        if (iter !== undefined) return copyMap(value, label, iter, next, seen)
      }
      if (instanceOf(value, Set)) {
        const values = tryBrand(() => setValues.call(value))
        if (values !== undefined) return copySet(value, label, values, next, seen)
      }
      if (Array.isArray(value)) {
        return hostRead(label, () => {
          if (seen.has(value)) throw typeError(`${label} produced a circular value.`)
          seen.add(value)
          try {
            const length = value.length
            if (length > MAX_ARRAY_LENGTH) {
              throw rangeError(`${label} produced an array of ${length} items; at most ${MAX_ARRAY_LENGTH} can cross.`)
            }
            // Filled in order so the copy stays a dense array; holes stay holes, as a copy made with `map` would leave them.
            const items: Array<Value> = []
            for (let index = 0; index < length; index += 1) {
              if (index in value) items[index] = next(value[index], `${label}[${index}]`, index)
            }
            items.length = length
            return new Arr(builtins.Array, items)
          } finally {
            seen.delete(value)
          }
        })
      }
      const prototype = Object.getPrototypeOf(value)
      if (
        (prototype === Object.prototype || prototype === null) &&
        !ArrayBuffer.isView(value) &&
        !StreamingResponse.is(value) &&
        !(Symbol.toStringTag in value) &&
        objectToString.call(value) === "[object Object]"
      )
        return copyPlainObject(value)
      // Tier 2: cross-realm built-ins and built-ins with non-default prototypes. It runs only when Tier 1 did not match,
      // so the common plain object and array path never throws a TypeError to probe a brand.
      const crossTime = tryBrand(() => dateGetTime.call(value))
      if (crossTime !== undefined) return copyDate(crossTime)
      const crossSource = tryBrand(() => regexpSource.call(value))
      if (typeof crossSource === "string") {
        const flags = tryBrand(() =>
          regexpFlagGetters.map(([flag, getter]) => (getter.call(value) === true ? flag : "")).join(""),
        )
        if (flags !== undefined) return copyRegExp(crossSource, flags)
      }
      const crossBufferByteLength = tryBrand(() => arrayBufferByteLength.call(value))
      if (crossBufferByteLength !== undefined) return copyArrayBuffer(value as ArrayBuffer)
      if (domExceptionName !== undefined) {
        const crossDomName = tryBrand(() => domExceptionName.call(value))
        if (typeof crossDomName === "string") {
          const crossDomMessage = tryBrand(() => domExceptionMessage?.call(value))
          if (typeof crossDomMessage === "string") return copyError(builtins.DOMException, crossDomMessage, crossDomName)
        }
      }
      const crossHref = tryBrand(() => urlHref.call(value))
      if (typeof crossHref === "string") return copyURL(crossHref)
      const crossParamsEntries = tryBrand(() => Array.from(urlSearchParamsEntries.call(value)))
      if (crossParamsEntries !== undefined) return copyURLSearchParams(crossParamsEntries)
      const crossHeaderEntries = tryBrand(() => Array.from(headersEntries.call(value)))
      if (crossHeaderEntries !== undefined) return copyHeaders(crossHeaderEntries)
      const crossMapIter = tryBrand(() => mapEntries.call(value))
      if (crossMapIter !== undefined) return copyMap(value, label, crossMapIter, next, seen)
      const crossSetValues = tryBrand(() => setValues.call(value))
      if (crossSetValues !== undefined) return copySet(value, label, crossSetValues, next, seen)
      // A plain object with a custom `Symbol.toStringTag` (or a rebuilt plain prototype) still copies as plain data.
      if (prototype === Object.prototype || prototype === null) return copyPlainObject(value)
      throw typeError(`${label} produced ${describeHost(value)}, which the program cannot hold.`)
    }
    if (value !== null && typeof value === "object") {
      const object = value
      return hostRead(label, () => fromHostObject(object))
    }
    throw typeError(`${label} produced ${describeHost(value)}, which the program cannot hold.`)
  }

  // A host function as a program function: its calls go through the run's host calls (see `HostCalls.call`). The
  // name and length come from the host function, read once, and only as text and a count.
  // `callee` is the program function calling it, when that is not the one made here (see `rewrap`).
  const wrap = (
    fn: Fn<unknown> | DurableFn<unknown>,
    label: string,
    target: HostTarget,
    source?: Function,
    callee?: Obj,
    getterName?: string,
  ) => {
    const named = hostRead(label, () =>
      source ?? (instanceOf(fn, Fn) ? (fn.source ?? fn.run) : undefined),
    )
    const own: unknown = hostRead(label, () => named?.name)
    // A host function made inline has no name of its own: it is named by where it is.
    const name =
      getterName ??
      (source === undefined && (typeof own !== "string" || own === "") ? label.slice(label.lastIndexOf(".") + 1) : own)
    const length: unknown = hostRead(label, () => (getterName !== undefined ? 0 : (named?.length ?? 0)))
    const constructible = hostRead(label, () => instanceOf(fn, Fn) && fn.constructible)
    const made = native(builtins, {
      runtime: "host",
      name: typeof name === "string" ? name : "",
      length: typeof length === "number" && Number.isSafeInteger(length) && length >= 0 ? length : 0,
      call: (_, values, site) => ctx.vm.hosts.call(fn, values, site, target, callee ?? made),
      ...(constructible
        ? { construct: (values, _, site) => ctx.vm.hosts.call(fn, values, site, target, callee ?? made) }
        : {}),
    })
    return made
  }

  // A namespace among the globals: a path the program reads into, whose calls ask `resolve` for the function.
  const namespace = (value: Namespace<unknown>, label: string, global: ReadonlyArray<string>) => {
    ctx.hostNamespaces.set(label, {
      keys: (path) => value.keys(path, ctx.vm.hosts.runIdFor(ctx.vm.activeTag)),
      call: (path, values, site) => {
        const found = value.resolve(path, ctx.vm.hosts.runIdFor(ctx.vm.activeTag))
        if (found instanceof HostFailure) throw found
        return ctx.vm.hosts.call(
          found,
          values,
          site,
          {
            label: path.reduce<string>((at, key) => member(at, key), label),
            path: [...global, ...path],
            owner: undefined,
          },
          new HostNamespace(label, path),
        )
      },
    })
    shape.push(`${label} (namespace)`)
    return new HostNamespace(label, [])
  }

  const failure = (reason: unknown, label: string): unknown => {
    if (
      instanceOf(reason, HostFailure) ||
      instanceOf(reason, PendingThrow) ||
      instanceOf(reason, Interruption) ||
      instanceOf(reason, Throw)
    ) {
      return reason
    }
    try {
      return new Throw(fromHost(reason, label))
    } catch (error) {
      return error
    }
  }

  const hooks = (owner: string) => {
    const snapshot = owners.get(owner)
    if (snapshot === undefined) throw new SnapshotError(`The host function ${owner} has no snapshot hooks.`)
    return snapshot
  }

  ctx.hosts = {
    shape,
    toHost: (values, label, waiting, back) =>
      values.map((item, index) => {
        const copied = toHost(
          item,
          `Argument ${index + 1} to ${label}`,
          0,
          new Set(),
          translate.promises === "await" ? waiting : undefined,
          back,
        )
        return copied === OMITTED ? undefined : copied
      }),
    fromHost: (value, label, owner) =>
      fromHost(value, label, 0, new Set(), {
        within:
          owner !== undefined && ((typeof value === "object" && value !== null) || typeof value === "function")
            ? { owner, root: value, path: [] }
            : undefined,
      }),
    failure,
    isPending: (value) => isPromise(value) || instanceOf(value, HostWork),
    invoke: (fn, args, key, label) => {
      let result: unknown
      let controller: AbortController | undefined
      try {
        result = fn.run(args, {
          key,
          suspending: () => false,
          get signal() {
            return (controller ??= new AbortController()).signal
          },
          context: undefined,
        })
      } catch (reason) {
        throw failure(reason, label)
      }
      if (instanceOf(result, HostWork)) {
        promiseControllers.set(result, () => controller)
        return { kind: "block", work: result }
      }
      if (isPromise(result)) {
        promiseControllers.set(result, () => controller)
        return { kind: "pending", work: result }
      }
      return { kind: "value", value: result }
    },
    resolve: (path, runId) => {
      let at: unknown = globals
      for (let index = 0; index < path.length; index++) {
        if (at instanceof Namespace) {
          const found = at.resolve(path.slice(index), runId ?? ctx.vm.hosts.runIdFor(ctx.vm.activeTag))
          return found instanceof HostFailure ? undefined : found
        }
        const key = path[index]!
        if (at instanceof Fn || at instanceof DurableFn) {
          if (at.properties === undefined || !Object.hasOwn(at.properties, key)) return undefined
          at = at.properties[key]
          continue
        }
        if (typeof at === "function") {
          if (!Object.prototype.propertyIsEnumerable.call(at, key)) return undefined
          at = (at as unknown as { readonly [key: string]: unknown })[key]
          continue
        }
        if (typeof at !== "object" || at === null || !Object.hasOwn(at, key)) return undefined
        at = (at as { readonly [key: string]: unknown })[key]
      }
      return at instanceof Fn || at instanceof DurableFn ? at : at instanceof Getter ? at.fn : undefined
    },
    origin: (value) => origins.get(value),
    blocksSuspend: (value) => {
      const held = heldBy.get(value)
      return held !== undefined && held.live() ? held.label : undefined
    },
    signalSource: (value) => signalOf.get(value as AbortSignal),
    signalFor: (signal) => ensureHostSignal(signal).signal,
    syncSignal: (signal) => {
      if (signal.aborted) abortHostSignal(signal)
      else watchSignalTree(ctx, signal)
    },
    abortSignal: abortHostSignal,
    encode: (owner, root) => hostStep(owner, "save", () => hooks(owner).encode(root)),
    decode: (owner, data) => {
      const root = hostStep(owner, "restore", () => hooks(owner).decode(data))
      if ((typeof root !== "object" && typeof root !== "function") || root === null) {
        throw new SnapshotError(
          `The host function ${owner} restored a value it returned as ${typeof root}, not an object.`,
        )
      }
      return root
    },
    rewrap: (target, origin) => {
      const host = origin.path.reduce<unknown>((at, key) => {
        if (at instanceof Fn || at instanceof DurableFn) {
          return typeof key === "string" && at.properties !== undefined && Object.hasOwn(at.properties, key)
            ? at.properties[key]
            : undefined
        }
        return (typeof at === "object" && at !== null) || typeof at === "function"
          ? (at as { readonly [key: string | number]: unknown })[key]
          : undefined
      }, origin.root)
      const hostFn = host instanceof Getter ? host.fn : host
      if (typeof hostFn !== "function" && !(hostFn instanceof Fn) && !(hostFn instanceof DurableFn)) {
        throw new SnapshotError(
          `The host function ${origin.owner} restored a value with no function at ${origin.label}, so this state can't resume.`,
        )
      }
      const made = wrap(
        typeof hostFn === "function" ? plain(hostFn) : hostFn,
        origin.label,
        { label: origin.label, path: undefined, owner: origin.owner },
        typeof hostFn === "function" ? hostFn : undefined,
        target,
      )
      // The restored function keeps its own properties; only what calling it does comes from the new one.
      Object.assign(target, {
        tag: made.tag,
        call: made.call,
        construct: made.construct,
        callback: made.callback,
        wantsSite: made.wantsSite,
      })
      origins.set(target, origin)
      if (typeof host === "function") hosted.set(target, host)
    },
  }

  return Object.entries(globals).map(
    ([name, value]) => [name, fromHost(value, name, 0, new Set(), { global: [name], installed: true })] as const,
  )
}

// Runs a host function's `snapshot` hook; what goes wrong is the state's problem, said as such.
const hostStep = <A>(owner: string, what: "save" | "restore", step: () => A): A => {
  try {
    return step()
  } catch (error) {
    if (error instanceof SnapshotError) throw error
    throw new SnapshotError(
      `The host function ${owner} couldn't ${what} a value it returned: ${error instanceof Error ? error.message : String(error)}`,
    )
  }
}

/**
 * An error crosses as its name, message, `cause`, and own enumerable fields, such as Node's `code`, `errno`,
 * `syscall`, and `path`. `stack` stays on its own side, `message` crosses once as text, and no field may shadow an
 * Error method. A field that cannot cross (a socket, a handle, a function) is left behind so the error itself always
 * arrives.
 */
const uncrossed = new Set(["stack", "message", "constructor", "toString", "__proto__"])
const left = Symbol("left behind")
const NOT_PLAIN = Symbol("not plain")
const crossing = <T>(convert: () => T): T | typeof left => {
  try {
    return convert()
  } catch (reason) {
    if (instanceOf(reason, PendingThrow)) return left
    throw reason
  }
}

const hostErrors = new Map<string, ErrorConstructor>([
  ["TypeError", TypeError],
  ["RangeError", RangeError],
  ["SyntaxError", SyntaxError],
  ["ReferenceError", ReferenceError],
  ["EvalError", EvalError],
  ["URIError", URIError],
])

// The primitives the interpreter operates on; symbols and BigInts are not among them.
const isPrimitive = (value: unknown): value is string | number | boolean | null | undefined =>
  value === null ||
  value === undefined ||
  typeof value === "string" ||
  typeof value === "number" ||
  typeof value === "boolean"

const describeHost = (value: unknown): string => {
  if (value === functionMarker) return "a function marker"
  if (typeof value !== "object" || value === null) return `a ${typeof value}`
  try {
    // Cap the prototype walk so a Proxy whose `getPrototypeOf` trap returns itself terminates.
    let at: object | null = value
    for (let steps = 0; at !== null && steps < 64; steps += 1) {
      const desc = Object.getOwnPropertyDescriptor(at, "constructor")
      if (desc !== undefined && "value" in desc && typeof desc.value === "function") {
        const nameDesc = Object.getOwnPropertyDescriptor(desc.value, "name")
        const name = nameDesc !== undefined && "value" in nameDesc ? nameDesc.value : undefined
        if (typeof name !== "string" || name === "") return "an object"
        return `${/^[AEIO]/.test(name) ? "an" : "a"} ${name}`
      }
      at = Object.getPrototypeOf(at)
    }
  } catch {
    return "an object"
  }
  return "an object"
}
