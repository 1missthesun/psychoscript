import { type DurableFn, type Fn, functionMarker } from "../runtime/contract.js"
import { Interpreter } from "../runtime/interpreter.js"
import {
  type AstNode,
  AsyncIteratorSymbol,
  HostFailure,
  IteratorSymbol,
  Lost,
  lostError,
  PendingThrow,
  Throw,
  ToPrimitiveSymbol,
  ToStringTagSymbol,
} from "../runtime/model.js"
import {
  AbortControllerObj,
  AbortSignalObj,
  accessorFunction,
  accessorHalf,
  Arguments,
  Arr,
  BoundFn,
  Callable,
  type Getter,
  isProgramAccessor,
  type Setter,
  ArrayBufferObj,
  Bytes,
  changed,
  DataViewObj,
  type HostTypedArray,
  hostKind,
  typedArrayNames,
  type TypedArrayKind,
  TypedArrayObj,
  DateObj,
  ErrorObj,
  StackSlot,
  GeneratorObj,
  HeadersObj,
  HostNamespace,
  IteratorObj,
  MapObj,
  Native,
  Obj,
  Position,
  PromiseObj,
  RegExpObj,
  Resolver,
  SetObj,
  type Slot,
  URLObj,
  type Value,
  URLSearchParamsObj,
  WeakMapObj,
  WeakSetObj,
  Protector,
} from "../runtime/objects.js"
import { MAX_BIGINT_BITS } from "../runtime/limits.js"
import { nodeId } from "../runtime/source.js"
import { Convert, Interruption, Invoke, Prefetch } from "../runtime/signals.js"
import { deleted, OrderedTable } from "../runtime/table.js"
import { AsyncFromSyncIterator } from "../generators.js"
import { HostCall, Resolving } from "../scheduler.js"
import { BufferObj } from "../stdlib/buffer.js"
import { TextDecoderObj } from "../stdlib/bytes.js"

// A graph codec for a run's state: every object reachable from the roots becomes one record, so identity, sharing,
// and cycles survive, and every value inside a record is tagged JSON. Built-ins, AST nodes, bytecode, and the VM's
// own objects are named rather than copied; a value with no data form (a live host function, say) becomes a `Lost`
// placeholder. Nothing here evaluates anything: decoding only allocates and assigns.

/** A plain JSON value, as a snapshot holds it. */
export type Json = null | boolean | number | string | ReadonlyArray<Json> | { readonly [key: string]: Json }

/**
 * A value inside a record: a JSON primitive, or a tag (an array whose first item says what it is):
 * - `["u"]` undefined, `["n", "NaN" | "Infinity" | "-Infinity" | "-0"]` a number JSON cannot spell, `["-"]` an absent
 *   field, `["h"]` an array hole, `["b", digits]` a BigInt in hexadecimal with an optional `-`;
 * - `["s", name]` an interpreter symbol;
 * - `["i", name]` a built-in or host global, unchanged since the runtime was made;
 * - `["a", source, index]` an AST node (a call site, an error's location);
 * - `["x", data]` something the VM names itself (compiled code, by source and function index);
 * - `["$", id]` an interned string from `strings` (property keys in `Obj.o` and `Object`/`Error.e` use a bare `id`);
 * - `["r", id]` another record.
 */
export type Encoded = string | number | boolean | null | ReadonlyArray<Json>

/** One object of the graph. `t` says how to read the rest. */
export type Record = { readonly t: string; readonly [field: string]: Json }

/** A saved state can't be read, or doesn't fit this runtime. */
export class SnapshotError extends Error {
  override readonly name = "SnapshotError"
}

/**
 * Where a function inside a value a host function returned came from, so a saved state can name it instead of losing
 * it: the host function whose `snapshot` hooks save that value (`owner`, by label), the value (`root`), and the path
 * from there to the function.
 */
export type HostOrigin = {
  readonly owner: string
  readonly root: object
  readonly path: ReadonlyArray<string | number>
  /** What the program calls it, for its errors (`fetch.text`). */
  readonly label: string
}

/**
 * How a run meets its host globals (see `hostGlobals`): values crossing in each direction, calling host functions, and
 * saving and restoring the functions inside values they returned.
 */
export type HostBridge = {
  /** What a saved state must find again on resume: the host functions with `snapshot` hooks, and the namespaces. */
  readonly shape: ReadonlyArray<string>
  /**
   * Program values as host values, for a call's arguments. When the runtime awaits promises in arguments, one that
   * hasn't fulfilled goes in `waiting` instead, and the arguments are to cross again once it settles. A function
   * inside a result crosses back as its host function and is added to `back`; without `back` it is treated like any
   * function.
   */
  readonly toHost: (
    values: ReadonlyArray<Value>,
    label: string,
    waiting: Array<PromiseObj>,
    back: Array<Function> | undefined,
  ) => ReadonlyArray<unknown>
  /** A host value as a program value, for what a call returned; `owner`'s `snapshot` hooks can save it. */
  readonly fromHost: (value: unknown, label: string, owner: string | undefined) => Value
  /** What a call's failure is to the program. */
  readonly failure: (reason: unknown, label: string) => unknown
  /** Whether a call's result is still pending: a Promise or `HostWork`. */
  readonly isPending: (value: unknown) => boolean
  /** Calls a host function now: its value, what it left pending, or the `HostWork` to block on. */
  readonly invoke: (
    fn: Fn<unknown>,
    args: ReadonlyArray<unknown>,
    key: string,
    label: string,
  ) =>
    | { readonly kind: "value"; readonly value: unknown }
    | { readonly kind: "pending" | "block"; readonly work: unknown }
  /** The host function at `path` among the run's host globals, for a resumed call. */
  readonly resolve: (path: ReadonlyArray<string>, runId?: string) => Fn<unknown> | DurableFn<unknown> | undefined
  /** Where a program function wrapping a host function came from, when its owner can save it. */
  readonly origin: (value: object) => HostOrigin | undefined
  /** A returned value as its owner saves it. */
  readonly encode: (owner: string, root: object) => unknown
  /** A returned value back from what `encode` gave. */
  readonly decode: (owner: string, data: unknown) => object
  /** Makes `target`, a restored program function, call the host function `origin` leads to. */
  readonly rewrap: (target: Native, origin: HostOrigin) => void
  /**
   * What a program function stands for when it is live host state that blocks a suspend (see `StreamingResponse`):
   * the label of the call that returned it.
   */
  readonly blocksSuspend?: (value: Native) => string | undefined
  /** The program signal behind a host `AbortSignal` produced by `toHost`, if any. */
  readonly signalSource?: (value: object) => AbortSignalObj | undefined
  /** Allocates the host `AbortSignal` linked to `signal` during restore (before its fields are filled). */
  readonly signalFor?: (signal: AbortSignalObj) => AbortSignal
  /** Syncs a restored host `AbortSignal` with `signal` once its fields are filled and validated. */
  readonly syncSignal?: (signal: AbortSignalObj) => void
  /** Propagates a program signal's abort to its linked host `AbortSignal`, if any. */
  readonly abortSignal?: (signal: AbortSignalObj) => void
}

/** What the encoder asks of the runtime whose state it saves. */
export type EncodeEnv = {
  /** The name of a built-in or host global object. */
  readonly nameOf: (value: Obj) => string | undefined
  /** Whether a named object is still as the runtime made it, so its name alone restores it. */
  readonly unchanged: (value: Obj) => boolean
  /** The anchors: objects the restored runtime already has, filled in place (the VM, its scheduler, ...). */
  readonly anchorOf: (value: object) => string | undefined
  readonly nodeId: (node: AstNode) => readonly [source: string, index: number] | undefined
  /** Values with no data form are reported here; strict encoding throws on the first instead. */
  readonly lost: Array<string>
  /** The labels of the live host values the state reaches that block a suspend (`HostBridge.blocksSuspend`). */
  readonly blocking?: Array<string> | undefined
  readonly strict: boolean
  readonly hosts?: HostBridge | undefined
  /** More classes to save (the VM's frames and closures), after the built-in ones. */
  readonly specs?: ReadonlyArray<ClassSpec> | undefined
  /** The data the VM names an object or symbol by, saved as `["x", data]`, instead of copying it. */
  readonly external?: ((value: object | symbol) => Json | undefined) | undefined
}

/** What the decoder asks of the fresh runtime it restores into. */
export type DecodeEnv = {
  readonly named: (name: string) => Obj | undefined
  readonly anchor: (name: string) => object | undefined
  readonly node: (source: string, index: number) => AstNode | undefined
  /** An `Interruption`. */
  readonly interruption: () => Interruption
  readonly hosts?: HostBridge | undefined
  readonly specs?: ReadonlyArray<ClassSpec> | undefined
  /** What `EncodeEnv.external` named. */
  readonly external?: ((data: Json) => unknown) | undefined
}

// --- Registries ---

const symbols = new Map<string, symbol>([
  ["iterator", IteratorSymbol],
  ["asyncIterator", AsyncIteratorSymbol],
  ["toPrimitive", ToPrimitiveSymbol],
  ["toStringTag", ToStringTagSymbol],
  ["deleted", deleted],
  ["functionMarker", functionMarker],
])
const symbolNames = new Map([...symbols].map(([name, symbol]) => [symbol, name]))

/** How one class saves: its own fields in order, and how a restored instance is made whole. */
export type ClassSpec = {
  readonly name: string
  readonly ctor: Function
  /** Saved fields, in the order a constructor makes them. */
  readonly fields: ReadonlyArray<string>
  /**
   * Saved fields holding a VM-internal record that many objects share as a value (an array's element attributes), so
   * `walkGraph` doesn't treat it as an object they share.
   */
  readonly inert?: ReadonlyArray<string>
  /** Own fields that are not saved: caches and runtime configuration, set to `reset`'s values. */
  readonly skip?: ReadonlyArray<string>
  /** Own fields with the same value on every instance. */
  readonly constants?: Readonly<{ [field: string]: unknown }>
  /** An `Obj`: its prototype, extensibility, and properties are saved too. */
  readonly obj?: boolean
  /** The restored runtime already has this object; it is filled in place. */
  readonly anchor?: string
  /** Sets fields that are not saved, once the saved ones are in. */
  readonly reset?: (value: never) => void
  /** The saved fields' values, when they are not the own fields as they are (a frame saves its live registers only). */
  readonly view?: (value: never) => ReadonlyArray<unknown>
}

// `intrinsic` is not saved: a restored object is the program's, or a named intrinsic that keeps its own.
const objFields = ["props", "extensible", "proto", "intrinsic"]
const callable = { tag: "Function" }

// Built on first use: the VM's modules and this one import each other, so the classes aren't there at load time.
const builtinSpecs = (): ReadonlyArray<ClassSpec> => [
  { name: "Obj", ctor: Obj, fields: [], obj: true, constants: { tag: "Object" } },
  { name: "Arr", ctor: Arr, fields: ["items", "elements"], inert: ["elements"], obj: true, constants: { tag: "Array" } },
  { name: "ErrorObj", ctor: ErrorObj, fields: ["failure"], obj: true, constants: { tag: "Error" } },
  { name: "Arguments", ctor: Arguments, fields: [], obj: true, constants: { tag: "Arguments" } },
  // Only named natives are saved (by name); an unnamed one is a host function, saved as `LostNative`.
  { name: "Native", ctor: Native, fields: [], skip: ["length", "call", "construct", "callback", "wantsSite"], obj: true },
  {
    name: "BoundFn",
    ctor: BoundFn,
    fields: ["length", "target", "boundThis", "boundArgs"],
    obj: true,
    constants: { ...callable, construct: undefined, callback: true },
  },
  {
    name: "Resolver",
    ctor: Resolver,
    fields: ["length", "resolving", "kind"],
    obj: true,
    constants: { ...callable, construct: undefined, callback: true },
  },
  {
    name: "PromiseObj",
    ctor: PromiseObj,
    fields: ["state", "result", "reactions", "handled", "id"],
    obj: true,
    constants: { tag: "Promise" },
  },
  {
    name: "GeneratorObj",
    ctor: GeneratorObj,
    fields: ["state", "frame", "queue", "asynchronous"],
    obj: true,
    constants: { tag: "Generator" },
  },
  { name: "IteratorObj", ctor: IteratorObj, fields: ["cursor", "tag"], obj: true },
  { name: "DateObj", ctor: DateObj, fields: ["time"], obj: true, constants: { tag: "Date" } },
  {
    name: "RegExpObj",
    ctor: RegExpObj,
    fields: ["source", "flags", "lastIndex"],
    skip: ["compiled"],
    obj: true,
    constants: { tag: "RegExp" },
    reset: (value: { compiled: unknown }) => {
      value.compiled = undefined
    },
  },
  { name: "MapObj", ctor: MapObj, fields: ["map"], obj: true, constants: { tag: "Map" } },
  { name: "SetObj", ctor: SetObj, fields: ["set"], obj: true, constants: { tag: "Set" } },
  { name: "WeakMapObj", ctor: WeakMapObj, fields: ["map"], obj: true, constants: { tag: "WeakMap" } },
  { name: "WeakSetObj", ctor: WeakSetObj, fields: ["set"], obj: true, constants: { tag: "WeakSet" } },
  {
    name: "URLSearchParamsObj",
    ctor: URLSearchParamsObj,
    fields: ["params"],
    obj: true,
    constants: { tag: "URLSearchParams" },
  },
  { name: "HeadersObj", ctor: HeadersObj, fields: ["headers"], obj: true, constants: { tag: "Headers" } },
  {
    name: "AbortSignalObj",
    ctor: AbortSignalObj,
    fields: [
      "aborted",
      "reason",
      "onabort",
      "listeners",
      "nextListenerId",
      "sources",
      "dependents",
      "removals",
      "timeoutAt",
      "readyTurn",
      "cellTag",
      "watched",
    ],
    obj: true,
    constants: { tag: "AbortSignal" },
    reset: checkAbortSignal,
  },
  {
    name: "AbortControllerObj",
    ctor: AbortControllerObj,
    fields: ["signal"],
    obj: true,
    constants: { tag: "AbortController" },
    reset: (controller: { signal: unknown }) => {
      if (!(controller.signal instanceof AbortSignalObj)) invalid("an AbortController holds no AbortSignal.")
    },
  },
  { name: "URLObj", ctor: URLObj, fields: ["searchParams", "url"], obj: true, constants: { tag: "URL" } },
  { name: "ArrayBufferObj", ctor: ArrayBufferObj, fields: ["data"], obj: true, constants: { tag: "ArrayBuffer" } },
  { name: "TypedArrayObj", ctor: TypedArrayObj, fields: ["array", "buffer"], obj: true, reset: checkTypedArray },
  { name: "Bytes", ctor: Bytes, fields: ["array", "buffer"], obj: true, reset: checkTypedArray },
  { name: "BufferObj", ctor: BufferObj, fields: ["array", "buffer"], obj: true, reset: checkTypedArray },
  {
    name: "DataViewObj",
    ctor: DataViewObj,
    fields: ["view", "buffer"],
    obj: true,
    constants: { tag: "DataView" },
    reset: (value: { view: unknown; buffer: unknown }) => {
      const buffer = value.buffer instanceof ArrayBufferObj ? value.buffer.data : undefined
      if (!(value.view instanceof DataView) || value.view.buffer !== buffer) {
        invalid("a DataView is not a view of its buffer.")
      }
    },
  },
  {
    name: "TextDecoderObj",
    ctor: TextDecoderObj,
    fields: ["decoder", "ignoreBOM", "queued", "seen"],
    obj: true,
    constants: { tag: "Object" },
  },
  {
    name: "AsyncFromSyncIterator",
    ctor: AsyncFromSyncIterator,
    fields: ["sync", "site"],
    obj: true,
    constants: { tag: "AsyncFromSyncIterator" },
  },
  {
    name: "Position",
    ctor: Position,
    fields: ["index", "done", "source", "kind", "arrays"],
    // A cursor steps by its index natively (for...of, Map and Set forEach), so it must be one it could have reached.
    reset: (position: { index: unknown; done: unknown; kind: unknown; arrays: unknown }) => {
      if (
        typeof position.done !== "boolean" ||
        !Number.isSafeInteger(position.index) ||
        (position.index as number) < 0 ||
        (position.kind !== "keys" && position.kind !== "values" && position.kind !== "entries") ||
        !(position.arrays instanceof Obj)
      )
        invalid("an iteration cursor is malformed.")
    },
  },
  {
    name: "OrderedTable",
    ctor: OrderedTable,
    fields: ["keys", "values", "cursors", "tombstones", "pruneAt"],
    skip: ["index"],
    // The index is derived from the keys.
    reset: (table: { keys: Array<unknown>; index: Map<unknown, number> }) => {
      table.index = new Map()
      table.keys.forEach((key, at) => {
        if (key !== deleted) table.index.set(key, at)
      })
    },
  },
  {
    name: "HostCall",
    ctor: HostCall,
    fields: [
      "status",
      "data",
      "id",
      "key",
      "label",
      "path",
      "owner",
      "policy",
      "args",
      "blocking",
      "resolving",
      "site",
      "tag",
    ],
    skip: ["fn", "work", "holdsFunctions"],
    // A call holding host functions is never saved.
    reset: (call: { holdsFunctions: boolean }) => {
      call.holdsFunctions = false
    },
  },
  { name: "Resolving", ctor: Resolving, fields: ["done", "scheduler", "promise", "site"] },
  { name: "Throw", ctor: Throw, fields: ["value", "node", "trace"], reset: checkLocated },
  {
    name: "PendingThrow",
    ctor: PendingThrow,
    fields: ["type", "message", "kind", "suggestions", "node", "trace", "value"],
    reset: checkLocated,
  },
  { name: "Convert", ctor: Convert, fields: ["hints", "values", "ordinal", "coerce"] },
  { name: "Prefetch", ctor: Prefetch, fields: ["reads"] },
  { name: "Invoke", ctor: Invoke, fields: ["callable", "thisValue", "args", "site"] },
  { name: "HostNamespace", ctor: HostNamespace, fields: ["root", "path"] },
  { name: "Lost", ctor: Lost, fields: ["description"] },
  { name: "Protector", ctor: Protector, anchor: "protector", fields: ["intact"] },
  {
    name: "Interpreter",
    ctor: Interpreter,
    anchor: "ctx",
    fields: ["logs", "globalScope", "modules", "namespaces", "protector", "consoleState"],
    skip: ["builtins", "vm", "intrinsics", "hosts", "hostNamespaces", "moduleGlobals", "sources", "prelude", "made", "intrinsicGlobals", "intrinsicScope"],
  },
]

let builtins: { readonly byCtor: Map<Function, ClassSpec>; readonly byName: Map<string, ClassSpec> } | undefined

const builtinRegistry = () => {
  if (builtins !== undefined) return builtins
  const specs = builtinSpecs()
  builtins = {
    byCtor: new Map(specs.map((spec) => [spec.ctor, spec])),
    byName: new Map(specs.map((spec) => [spec.name, spec])),
  }
  return builtins
}

// A function a host function returned while the program ran, which has no data form: saved as `LostNative`.
const hostFunction: ClassSpec = {
  name: "LostNative",
  ctor: Native,
  fields: ["length"],
  // What calling it does comes from the restored runtime: a function that throws, or the host's function again.
  skip: ["call", "construct", "callback", "wantsSite"],
  obj: true,
  constants: callable,
}

/** Host error classes that can travel as a failure, by name. */
const errorClasses = new Map<string, Function>([
  ["Error", Error],
  ["TypeError", TypeError],
  ["RangeError", RangeError],
  ["SyntaxError", SyntaxError],
  ["ReferenceError", ReferenceError],
  ["EvalError", EvalError],
  ["URIError", URIError],
  ["HostFailure", HostFailure],
  ...(typeof DOMException === "undefined" ? [] : ([["DOMException", DOMException]] as const)),
])
const errorNames = new Map([...errorClasses].map(([name, ctor]) => [ctor, name]))

/** What the codec's records look like: a build with a different shape cannot read this one's snapshots. */
export const codecShape = (extra: ReadonlyArray<ClassSpec> = []): string =>
  JSON.stringify([
    [...builtinSpecs(), ...extra].map((spec) => [spec.name, spec.fields, spec.obj === true, spec.anchor ?? null]),
    [...symbols.keys()],
    [...errorClasses.keys()],
  ])

const registry = (extra: ReadonlyArray<ClassSpec> | undefined) => {
  const { byCtor, byName } = builtinRegistry()
  return extra === undefined || extra.length === 0
    ? { byCtor, byName }
    : {
        byCtor: new Map([...byCtor, ...extra.map((spec) => [spec.ctor, spec] as const)]),
        byName: new Map([...byName, ...extra.map((spec) => [spec.name, spec] as const)]),
      }
}

// --- Encoding ---

/** Walks every non-primitive object or user symbol reachable from `roots` using the codec's own class specs. */
export const walkGraph = (
  roots: ReadonlyArray<unknown>,
  options: {
    readonly specs?: ReadonlyArray<ClassSpec> | undefined
    readonly hosts?: HostBridge | undefined
    /** Return `false` to stop descending into `value` (it is not passed to `visit`). */
    readonly enter?: (value: object | symbol) => boolean
    readonly visit?: (value: object | symbol) => void
  },
): void => {
  const byCtor = registry(options.specs).byCtor
  const seen = new Set<object | symbol>()
  const stack: Array<unknown> = [...roots]
  const push = (value: unknown) => {
    if (value !== null && (typeof value === "object" || typeof value === "symbol")) stack.push(value)
  }
  while (stack.length > 0) {
    const item = stack.pop()
    if (item === null || (typeof item !== "object" && typeof item !== "symbol")) continue
    if (seen.has(item)) continue
    seen.add(item)
    if (typeof item === "symbol") {
      if (symbolNames.has(item)) continue
      if (options.enter?.(item) === false) continue
      options.visit?.(item)
      continue
    }
    if (options.enter?.(item) === false) continue
    options.visit?.(item)
    if (Array.isArray(item)) {
      if (item.length > 1024 && isSparseSample(item)) {
        const keys = Object.keys(item)
        for (let i = 0; i < keys.length; i++) push((item as unknown as { [key: string]: unknown })[keys[i]!])
      } else {
        for (let i = 0; i < item.length; i++) {
          const entry = item[i]
          if (entry !== undefined) push(entry)
        }
      }
      if (Object.hasOwn(item, "raw")) push((item as { raw?: unknown }).raw)
      continue
    }
    if (item instanceof Map) {
      for (const [k, v] of item) {
        push(k)
        push(v)
      }
      continue
    }
    if (item instanceof Set) {
      for (const v of item) push(v)
      continue
    }
    if (item instanceof URL) {
      push(item.searchParams)
      continue
    }
    if (ArrayBuffer.isView(item)) {
      push(item.buffer)
      continue
    }
    const spec = byCtor.get(item.constructor)
    if (spec !== undefined && spec.name !== "Native") {
      const record = item as { [field: string]: unknown }
      if (spec.view !== undefined) {
        for (const v of spec.view(item as never)) push(v)
      } else {
        for (const field of spec.fields) {
          if (Object.hasOwn(item, field) && spec.inert?.includes(field) !== true) push(record[field])
        }
      }
      if (item instanceof Obj) {
        if (item.proto !== null) push(item.proto)
        for (const [k, slot] of item.props) {
          if (typeof k === "symbol") push(k)
          if (slot instanceof StackSlot && slot.trace !== undefined) continue
          if ("value" in slot) push(slot.value)
          else {
            push(accessorFunction(slot.get))
            push(accessorFunction(slot.set))
          }
        }
      }
      continue
    }
    if (item instanceof Obj) {
      if (item instanceof Native) {
        const origin = options.hosts?.origin(item)
        if (origin !== undefined) push(origin.root)
      }
      if (item.proto !== null) push(item.proto)
      for (const [k, slot] of item.props) {
        if (typeof k === "symbol") push(k)
        if ("value" in slot) push(slot.value)
        else {
          push(accessorFunction(slot.get))
          push(accessorFunction(slot.set))
        }
      }
      continue
    }
    const vmSignal = options.hosts?.signalSource?.(item)
    if (vmSignal !== undefined) {
      push(vmSignal)
      continue
    }
    if (item instanceof Error) {
      const record = item as unknown as { [key: string]: unknown }
      for (const key of Object.keys(item)) push(record[key])
      continue
    }
    const proto = Object.getPrototypeOf(item)
    if (proto === Object.prototype || proto === null) {
      const record = item as { [key: string]: unknown }
      for (const key of Object.keys(item)) push(record[key])
    }
  }
}

// Minimum UTF-16 lengths for interning repeated strings:
// property keys encode as a bare id (`0` = 1 B), values as `["$",0]` (7+ B).
const MIN_INTERN_KEY = 2
const MIN_INTERN_VALUE = 12
const HOLE_TAG: Encoded = ["h"]
const ABSENT_TAG: Encoded = ["-"]

// Samples 64 evenly spaced slots (offset by `i & 1` to avoid even/odd aliasing) so huge sparse arrays
// like `a[10_000_000] = 1` bail out in O(1) without scanning every index.
const isSparseSample = (array: ReadonlyArray<unknown>): boolean => {
  const stride = Math.floor(array.length / 64)
  let holes = 0
  for (let i = 0; i < 64; i++) {
    const at = i * stride + (i & 1)
    if (array[at] === undefined && !(at in array)) holes++
  }
  return holes >= 32
}

// Checks whether an array with `length > 1024` may be sparse without calling `Object.keys` on dense arrays.
const isSparseArray = (array: ReadonlyArray<unknown>): boolean => {
  if (isSparseSample(array)) return true
  const len = array.length
  const limit = len >>> 1
  let holes = 0
  for (let i = 0; i < len; i++) {
    if (array[i] === undefined && !(i in array) && ++holes > limit) return true
  }
  return false
}

/** Encodes everything reachable from `roots`: the roots' values, the records they refer to, and any interned strings. */
export const encode = (
  roots: ReadonlyArray<unknown>,
  env: EncodeEnv,
): { readonly roots: Array<Encoded>; readonly records: Array<Record>; readonly strings?: Array<string> } => {
  const encoder = new Encoder(env)
  const encoded = new Array<Encoded>(roots.length)
  for (let i = 0; i < roots.length; i++) encoder.writeValue(encoded, i, roots[i])
  encoder.drain()
  return encoder.strings.length === 0
    ? { roots: encoded, records: encoder.records as Array<Record> }
    : { roots: encoded, records: encoder.records as Array<Record>, strings: encoder.strings }
}

class Encoder {
  readonly records: Array<Record | undefined> = []
  readonly strings: Array<string> = []
  // Maps a string to its first output slot before promotion, or its assigned index in `strings` once repeated.
  private readonly stringSeen = new Map<string, number | readonly [Array<Encoded>, number, boolean]>()
  private readonly stringRefs: Array<Encoded> = []
  private readonly ids = new Map<object, number>()
  private readonly work: Array<object> = []
  // A URL's `searchParams` is the same host object its URLSearchParams wraps; it is encoded once every URL is known.
  private readonly owners = new Map<URLSearchParams, URL>()
  private readonly params: Array<readonly [number, URLSearchParams]> = []
  // One `HostValue` record per value a host function returned, however many of its functions the state holds.
  private readonly roots = new Map<object, Encoded>()
  // Specs whose instances all have the same own fields, once one has passed `checkFields`.
  private readonly checked = new Set<ClassSpec>()
  private readonly specs: { readonly byCtor: Map<Function, ClassSpec>; readonly byName: Map<string, ClassSpec> }

  constructor(private readonly env: EncodeEnv) {
    this.specs = registry(env.specs)
  }

  value(value: unknown): Encoded {
    switch (typeof value) {
      case "string":
      case "boolean":
        return value
      case "undefined":
        return ["u"]
      case "number":
        if (Number.isFinite(value) && !Object.is(value, -0)) return value
        return ["n", Object.is(value, -0) ? "-0" : String(value)]
      case "symbol": {
        const name = symbolNames.get(value)
        const external = name === undefined ? this.env.external?.(value) : undefined
        if (external !== undefined) return ["x", external]
        if (name === undefined) throw new SnapshotError(`Codec gap: the symbol ${String(value)} has no name.`)
        return ["s", name]
      }
      case "bigint":
        // Hexadecimal converts in linear time either way; decimal is quadratic for large values.
        return ["b", value < 0n ? `-${(-value).toString(16)}` : value.toString(16)]
    }
    if (value === null) return null
    const object = value as object
    const external = this.env.external?.(object)
    if (external !== undefined) return ["x", external]
    if (object instanceof Obj) {
      const name = this.env.nameOf(object)
      if (name !== undefined && this.env.unchanged(object)) return ["i", name]
    } else if (!Array.isArray(object)) {
      const node = this.env.nodeId(object as AstNode)
      if (node !== undefined) return ["a", node[0], node[1]]
    }
    return this.ref(object)
  }

  writeValue(out: Array<Encoded>, at: number, value: unknown): void {
    const encoded = this.value(value)
    if (typeof encoded === "string" && encoded.length >= MIN_INTERN_VALUE) {
      this.putString(out, at, encoded, false)
      return
    }
    out[at] = encoded
  }

  private writeKey(out: Array<Encoded>, at: number, key: string): void {
    if (key.length >= MIN_INTERN_KEY) {
      this.putString(out, at, key, true)
      return
    }
    out[at] = key
  }

  private stringRef(id: number): Encoded {
    return (this.stringRefs[id] ??= ["$", id])
  }

  private putString(out: Array<Encoded>, at: number, value: string, isKey: boolean): void {
    const prev = this.stringSeen.get(value)
    if (prev === undefined) {
      out[at] = value
      this.stringSeen.set(value, [out, at, isKey])
      return
    }
    let id: number
    if (typeof prev === "number") {
      id = prev
    } else {
      id = this.strings.length
      this.strings.push(value)
      this.stringSeen.set(value, id)
      prev[0][prev[1]] = prev[2] ? id : this.stringRef(id)
    }
    out[at] = isKey ? id : this.stringRef(id)
  }

  drain(): void {
    for (let at = 0; at < this.work.length; at++) {
      const object = this.work[at]!
      const id = this.ids.get(object)!
      this.records[id] = this.record(object, id)
    }
    for (const [id, params] of this.params) {
      const owner = this.owners.get(params)
      this.records[id] =
        owner === undefined
          ? { t: "URLSearchParams", s: params.toString() }
          : { t: "URLSearchParams", o: this.ref(owner) }
    }
  }

  private ref(object: object): Encoded {
    const known = this.ids.get(object)
    if (known !== undefined) return ["r", known]
    const id = this.records.length
    this.ids.set(object, id)
    this.records.push(undefined)
    this.work.push(object)
    return ["r", id]
  }

  private record(object: object, id: number): Record | undefined {
    if (object instanceof Obj) {
      const name = this.env.nameOf(object)
      if (name !== undefined) {
        const spec = this.spec(object)
        return this.fields(object, spec, { t: "@", n: name, c: spec.name })
      }
    }
    if (Array.isArray(object)) {
      // A host tag's strings keep their `raw` (see `toHost`), for a call that starts again on resume.
      const raw = Object.hasOwn(object, "raw") ? this.value((object as { raw?: unknown }).raw) : undefined
      // A sparse array (`length` can be ten million with nothing in it) saves only the indexes it has.
      if (object.length > 1024 && isSparseArray(object)) {
        const present = Object.keys(object)
        if (present.length * 2 < object.length) {
          const entries: Array<Encoded> = []
          for (const key of present) {
            const index = Number(key)
            entries.push(index)
            this.writeValue(entries, entries.length, object[index])
          }
          return raw === undefined
            ? { t: "Array", l: object.length, s: entries }
            : { t: "Array", l: object.length, s: entries, r: raw }
        }
      }
      const items = new Array<Encoded>(object.length)
      for (let at = 0; at < object.length; at++) {
        const item = object[at]
        if (item === undefined && !(at in object)) items[at] = HOLE_TAG
        else this.writeValue(items, at, item)
      }
      return raw === undefined ? { t: "Array", v: items } : { t: "Array", v: items, r: raw }
    }
    if (object instanceof Map) {
      const entries: Array<Encoded> = []
      for (const [key, item] of object) {
        this.writeValue(entries, entries.length, key)
        this.writeValue(entries, entries.length, item)
      }
      const anchor = this.env.anchorOf(object)
      return anchor === undefined ? { t: "Map", e: entries } : { t: "Map", e: entries, a: anchor }
    }
    if (object instanceof Set) {
      const entries: Array<Encoded> = []
      for (const item of object) this.writeValue(entries, entries.length, item)
      return { t: "Set", e: entries }
    }
    const spec = this.specs.byCtor.get(object.constructor)
    if (spec !== undefined && spec.name !== "Native") {
      if (spec.anchor !== undefined && this.env.anchorOf(object) !== spec.anchor) {
        throw new SnapshotError(`Codec gap: a second ${spec.name} is reachable from the state.`)
      }
      return this.fields(object, spec, { t: spec.name })
    }
    if (object instanceof Native) {
      // A host function made while the program ran: inside a value a host function returned. That function saves the
      // value when it has `snapshot` hooks; otherwise its name says what was lost, which never fails a strict save.
      const origin = this.env.hosts?.origin(object)
      if (origin !== undefined) {
        const root = this.hostValue(origin.owner, origin.root)
        const path = [...origin.path]
        return this.fields(object, hostFunction, { t: "HostFunction", e: origin.owner, h: root, k: path, l: origin.label })
      }
      const blocking = this.env.hosts?.blocksSuspend?.(object)
      if (blocking !== undefined) this.env.blocking?.push(blocking)
      this.env.lost.push(`the function ${functionName(object)}`)
      return this.fields(object, hostFunction, { t: "LostNative" })
    }
    const proto = Object.getPrototypeOf(object)
    if (proto === Object.prototype || proto === null) {
      const entries: Array<Encoded> = []
      for (const key of Object.keys(object)) {
        this.writeKey(entries, entries.length, key)
        this.writeValue(entries, entries.length, (object as { [key: string]: unknown })[key])
      }
      return proto === null ? { t: "Object", e: entries, n: 1 } : { t: "Object", e: entries }
    }
    const vmSignal = this.env.hosts?.signalSource?.(object)
    if (vmSignal !== undefined) return { t: "HostAbortSignal", s: this.ref(vmSignal) }
    if (object instanceof Error) return this.error(object)
    if (object instanceof Interruption) return { t: "Interruption" }
    if (object instanceof URL) {
      this.owners.set(object.searchParams, object)
      return { t: "URL", h: object.href }
    }
    if (object instanceof URLSearchParams) {
      this.params.push([id, object])
      return undefined
    }
    if (object instanceof Date) return { t: "Date", v: this.value(object.getTime()) }
    if (object instanceof RegExp) return { t: "RegExp", s: object.source, f: object.flags }
    if (object instanceof Headers) return { t: "Headers", e: [...object].map(([key, item]) => [key, item]) }
    if (object instanceof DataView) {
      return { t: "DataView", b: this.ref(object.buffer), o: object.byteOffset, l: object.byteLength }
    }
    if (ArrayBuffer.isView(object)) {
      const array = object as HostTypedArray
      return { t: array[Symbol.toStringTag], b: this.ref(array.buffer), o: array.byteOffset, l: array.length }
    }
    if (object instanceof ArrayBuffer) return { t: "ArrayBuffer", d: base64(new Uint8Array(object)) }
    if (object instanceof TextDecoder) return { t: "TextDecoder", f: object.fatal, i: object.ignoreBOM }
    const what = typeof object === "function" ? "a host function" : `a host ${object.constructor?.name ?? "object"}`
    this.lose(what)
    return { t: "Lost", f: [what] }
  }

  // A value a host function returned, as its `snapshot.encode` saves it: plain data, checked before it is copied.
  private hostValue(owner: string, root: object): Encoded {
    const known = this.roots.get(root)
    if (known !== undefined) return known
    const data = plainData(this.env.hosts!.encode(owner, root), owner, new Set())
    const id = this.records.length
    const ref: Encoded = ["r", id]
    this.roots.set(root, ref)
    this.records.push(undefined)
    this.records[id] = { t: "HostValue", e: owner, d: this.value(data) }
    return ref
  }

  private lose(what: string): void {
    if (this.env.strict) throw new SnapshotError(`Codec gap: ${what} has no data form.`)
    this.env.lost.push(what)
  }

  private spec(object: object): ClassSpec {
    const spec = this.specs.byCtor.get(object.constructor)
    if (spec === undefined) throw new SnapshotError(`Codec gap: ${object.constructor.name} has no codec.`)
    return spec
  }

  // A class instance's saved fields, positional, with its `Obj` header when it is one, added to `out`.
  private fields(object: object, spec: ClassSpec, out: { t: string; [field: string]: Json }): Record {
    const record = object as { [field: string]: unknown }
    const fields = spec.fields
    if (!this.checked.has(spec)) this.checkFields(object, spec)
    const rawValues = spec.view !== undefined ? spec.view(object as never) : undefined
    const len = rawValues !== undefined ? rawValues.length : fields.length
    const values = new Array<Encoded>(len)
    if (rawValues !== undefined) {
      for (let i = 0; i < len; i++) this.writeValue(values, i, rawValues[i])
    } else {
      for (let i = 0; i < len; i++) {
        const field = fields[i]!
        if (Object.hasOwn(object, field)) this.writeValue(values, i, record[field])
        else values[i] = ABSENT_TAG
      }
    }
    out.f = values
    if (!(object instanceof Obj)) return out
    const props: Array<Encoded> = []
    for (const [key, slot] of object.props) {
      if (typeof key === "symbol") props.push(this.value(key))
      else this.writeKey(props, props.length, key)
      // An error's `stack` not read yet stays unformatted: its header is the error's name and message when it is.
      if (slot instanceof StackSlot && slot.trace !== undefined) {
        props.push(slot.trace, 16 | (slot.writable ? 1 : 0) | (slot.enumerable ? 2 : 0) | (slot.configurable ? 4 : 0))
      } else if ("value" in slot) {
        this.writeValue(props, props.length, slot.value)
        props.push((slot.writable ? 1 : 0) | (slot.enumerable ? 2 : 0) | (slot.configurable ? 4 : 0))
      } else {
        props.push(
          [this.accessorHalf(slot.get, key), this.accessorHalf(slot.set, key)],
          8 | (slot.enumerable ? 2 : 0) | (slot.configurable ? 4 : 0),
        )
      }
    }
    out.p = object.proto === null ? null : this.value(object.proto)
    out.x = object.extensible
    out.o = props
    return out
  }

  // Own fields the spec does not know are a codec gap: they would be silently dropped. Plain objects and arrays, most of
  // a state, only have the fields their constructors make, so the first of each is checked.
  private checkFields(object: object, spec: ClassSpec): void {
    for (const key of Object.keys(object)) {
      if (spec.fields.includes(key) || spec.skip?.includes(key) || (spec.constants !== undefined && key in spec.constants))
        continue
      if (spec.obj && (objFields.includes(key) || key === "tag" || key === "hasProgramAccessors" || key === "guard")) continue
      throw new SnapshotError(`Codec gap: ${spec.name}.${key} is not saved.`)
    }
    if (spec.ctor === Obj || spec.ctor === Arr) this.checked.add(spec)
  }

  // An accessor half: a program function as itself, a native one as its companion (a named intrinsic).
  private accessorHalf(half: Getter | Setter | Callable | undefined, key: string | symbol): Encoded {
    const fn = accessorFunction(half)
    if (half !== undefined && fn === undefined) {
      this.lose(`the native accessor ${String(key)}`)
      return this.value(undefined)
    }
    return this.value(fn)
  }

  private error(error: Error): Record {
    const name = errorNames.get(error.constructor)
    if (name === undefined) {
      // A failure only ever reaches the program when it is thrown, so it is saved as what throwing a lost value does.
      this.lose(`a host ${error.constructor.name}`)
      const lost = lostError(`An error of class ${error.constructor.name}`)
      return this.fields(lost, this.specs.byName.get("PendingThrow")!, { t: "PendingThrow" })
    }
    const fields: Array<Encoded> = []
    for (const key of Object.keys(error)) {
      if (key === "message" || key === "stack") continue
      this.writeKey(fields, fields.length, key)
      this.writeValue(fields, fields.length, (error as unknown as { [key: string]: unknown })[key])
    }
    return name === "DOMException"
      ? { t: "Error", c: name, m: error.message, n: error.name, e: fields }
      : { t: "Error", c: name, m: error.message, e: fields }
  }
}

// --- Decoding ---

/** Rebuilds the graph `encode` saved, filling anchors in place: the decoded roots. */
export const decode = (
  saved: {
    readonly roots: ReadonlyArray<unknown>
    readonly records: ReadonlyArray<unknown>
    readonly strings?: ReadonlyArray<unknown>
  },
  env: DecodeEnv,
): Array<unknown> => {
  const decoder = new Decoder(saved.records, saved.strings, env)
  for (let id = 0; id < saved.records.length; id++) decoder.shell(id)
  for (let id = 0; id < saved.records.length; id++) decoder.fill(id)
  decoder.finish()
  return saved.roots.map((root) => decoder.value(root))
}

// A spec's constants as entries, so a decoded instance gets them by plain assignment rather than `Object.assign`.
const constants = new WeakMap<ClassSpec, ReadonlyArray<readonly [string, unknown]>>()
const constantsOf = (spec: ClassSpec): ReadonlyArray<readonly [string, unknown]> => {
  let entries = constants.get(spec)
  if (entries === undefined) constants.set(spec, (entries = Object.entries(spec.constants ?? {})))
  return entries
}

const invalid = (message: string): never => {
  throw new SnapshotError(`Invalid snapshot: ${message}`)
}

/** A host typed array's or DataView's record type. */
const isView = (type: string): type is TypedArrayKind | "DataView" =>
  type === "DataView" || (typedArrayNames as ReadonlyArray<string>).includes(type)

function checkAbortSignal(value: {
  aborted: unknown
  onabort: unknown
  listeners: unknown
  nextListenerId: unknown
  sources: unknown
  dependents: unknown
  removals: unknown
  timeoutAt: unknown
  readyTurn: unknown
  cellTag: unknown
  watched: unknown
}): void {
  if (typeof value.aborted !== "boolean" || typeof value.watched !== "boolean") {
    invalid("an AbortSignal has an invalid flag.")
  }
  if (value.onabort !== null && !(value.onabort instanceof Callable)) {
    invalid("an AbortSignal's onabort is not callable.")
  }
  if (!Number.isSafeInteger(value.nextListenerId) || (value.nextListenerId as number) < 0) {
    invalid("an AbortSignal has an invalid listener counter.")
  }
  if (!Number.isSafeInteger(value.readyTurn) || (value.readyTurn as number) < 0) {
    invalid("an AbortSignal has an invalid turn counter.")
  }
  if (value.timeoutAt !== undefined && (typeof value.timeoutAt !== "number" || !Number.isFinite(value.timeoutAt))) {
    invalid("an AbortSignal has an invalid timeout deadline.")
  }
  if (value.cellTag !== undefined && (!Number.isSafeInteger(value.cellTag) || (value.cellTag as number) < 0)) {
    invalid("an AbortSignal has an invalid cell tag.")
  }
  if (
    !Array.isArray(value.sources) ||
    value.sources.some((item) => !(item instanceof AbortSignalObj)) ||
    !Array.isArray(value.dependents) ||
    value.dependents.some((item) => !(item instanceof AbortSignalObj))
  ) {
    invalid("an AbortSignal links to a non-AbortSignal.")
  }
  const isObj = (entry: unknown): entry is { readonly [key: string]: unknown } =>
    typeof entry === "object" && entry !== null && !Array.isArray(entry)
  if (
    !Array.isArray(value.listeners) ||
    value.listeners.some(
      (entry) =>
        !isObj(entry) ||
        !Number.isSafeInteger(entry.id) ||
        (entry.id as number) < 0 ||
        !(entry.listener instanceof Obj) ||
        typeof entry.once !== "boolean" ||
        typeof entry.capture !== "boolean" ||
        typeof entry.onabort !== "boolean" ||
        typeof entry.removed !== "boolean" ||
        (entry.signal !== undefined && !(entry.signal instanceof AbortSignalObj)),
    )
  ) {
    invalid("an AbortSignal has a malformed listener.")
  }
  if (
    !Array.isArray(value.removals) ||
    value.removals.some(
      (entry) =>
        !isObj(entry) ||
        !(entry.signal instanceof AbortSignalObj) ||
        !Number.isSafeInteger(entry.id) ||
        (entry.id as number) < 0,
    )
  ) {
    invalid("an AbortSignal has a malformed removal.")
  }
}

// A typed array's host array is of its kind (a Uint8Array exactly for Bytes), and its buffer, if it has one yet, holds it.
function checkTypedArray(value: { array: unknown; buffer: unknown; tag: unknown }): void {
  const array = value.array
  if (
    !ArrayBuffer.isView(array) ||
    array instanceof DataView ||
    value instanceof Bytes !== array instanceof Uint8Array ||
    (value.buffer !== undefined && !(value.buffer instanceof ArrayBufferObj && value.buffer.data === array.buffer))
  )
    invalid("a typed array is not a view of its buffer.")
  value.tag = (array as HostTypedArray)[Symbol.toStringTag]
}

const isRecord = (value: unknown): value is { readonly t: string; readonly [field: string]: unknown } =>
  typeof value === "object" &&
  value !== null &&
  !Array.isArray(value) &&
  typeof (value as { t?: unknown }).t === "string"

const list = (value: unknown, what: string): ReadonlyArray<unknown> =>
  Array.isArray(value) ? value : invalid(`${what} is not a list.`)

const text = (value: unknown, what: string): string =>
  typeof value === "string" ? value : invalid(`${what} is not text.`)

const count = (value: unknown, what: string): number =>
  Number.isSafeInteger(value) && (value as number) >= 0 ? (value as number) : invalid(`${what} is not a count.`)

const forbidden = new Set(["__proto__", "constructor", "prototype"])

// What `Vm.stackTrace` writes: at most 10 `    at` lines naming program locations, each name at most 200 characters.
const TRACE =
  /^(?:\n {4}at (?:async )?(?:[^\r\n\u2028\u2029]{1,200} \(<program>:[1-9]\d{0,8}:[1-9]\d{0,8}\)|<program>:[1-9]\d{0,8}:[1-9]\d{0,8})){1,10}$/

const isTrace = (value: unknown): value is string =>
  typeof value === "string" && value.length <= 4_000 && TRACE.test(value)

// A failure's location and stack reach its diagnostic's message, so they must be what the run would have made.
function checkLocated(failure: { readonly node?: unknown; readonly trace?: unknown }): void {
  if (failure.node !== undefined && nodeId(failure.node as AstNode) === undefined)
    invalid("a failure is located at something that is not a program node.")
  if (failure.trace !== undefined && failure.trace !== "" && !isTrace(failure.trace))
    invalid("a failure's stack is not stack lines.")
}

class Decoder {
  private readonly shells: Array<object | undefined>
  private readonly filled: Array<boolean>
  // Derived state is rebuilt once every record is filled in, since it reads other records.
  private readonly resets: Array<() => void> = []
  // Functions inside values host functions returned, wrapped again once every record is filled in.
  private readonly hostFunctions: Array<readonly [Native, { readonly [field: string]: unknown }]> = []
  private readonly hostSignals: Array<AbortSignalObj> = []
  // Those values, given back once each by their owner's `snapshot.decode`, by `HostValue` record.
  private readonly hostValues = new Map<number, object>()
  private readonly specs: { readonly byCtor: Map<Function, ClassSpec>; readonly byName: Map<string, ClassSpec> }
  private readonly strings: ReadonlyArray<string>
  // Built-ins by name, looked up once each: nearly every object names its prototype.
  private readonly named = new Map<string, Obj>()

  constructor(
    private readonly records: ReadonlyArray<unknown>,
    strings: ReadonlyArray<unknown> | undefined,
    private readonly env: DecodeEnv,
  ) {
    this.specs = registry(env.specs)
    this.strings =
      strings === undefined ? [] : list(strings, "the string table").map((item) => text(item, "an interned string"))
    this.shells = new Array(records.length)
    this.filled = new Array(records.length).fill(false)
  }

  private interned(raw: unknown): string {
    const id = count(raw, "a string id")
    if (id >= this.strings.length) invalid(`string ${id} does not exist.`)
    return this.strings[id]!
  }

  private at(id: number): { readonly t: string; readonly [field: string]: unknown } {
    const record = this.records[id]
    return isRecord(record) ? record : invalid(`record ${id} is malformed.`)
  }

  // Allocates the object a record restores, before anything is filled in, so references and cycles resolve.
  shell(id: number): object {
    const known = this.shells[id]
    if (known !== undefined) return known
    const record = this.at(id)
    const made = this.make(record, id)
    this.shells[id] = made
    return made
  }

  private make(record: { readonly t: string; readonly [field: string]: unknown }, id: number): object {
    if (isView(record.t)) {
      const buffer = this.value(record.b)
      if (!(buffer instanceof ArrayBuffer)) return invalid(`record ${id} names no buffer.`)
      const offset = count(record.o, "a byte offset")
      const length = count(record.l, "a length")
      const size = record.t === "DataView" ? 1 : hostKind(record.t).BYTES_PER_ELEMENT
      if (offset % size !== 0 || offset + length * size > buffer.byteLength) {
        return invalid(`record ${id} is not a view within its buffer.`)
      }
      if (record.t === "DataView") return new DataView(buffer, offset, length)
      return new (hostKind(record.t))(buffer, offset, length)
    }
    switch (record.t) {
      case "Array":
        return []
      case "Object":
        return record.n === 1 ? Object.create(null) : {}
      case "Map":
        return record.a === undefined ? new Map() : this.anchor(text(record.a, "an anchor"), Map)
      case "Set":
        return new Set()
      case "@": {
        const name = text(record.n, "a built-in name")
        const named = this.env.named(name)
        if (named === undefined) return invalid(`this runtime has no built-in or host global named ${name}.`)
        const spec = this.classSpec(record.c)
        if (named.constructor !== spec.ctor) return invalid(`${name} is not a ${spec.name} in this runtime.`)
        return named
      }
      case "LostNative":
      case "HostFunction":
        return Object.create(Native.prototype)
      case "HostValue":
        return {}
      case "Interruption":
        return this.env.interruption()
      case "Error": {
        const name = text(record.c, "an error class")
        const ctor = errorClasses.get(name) ?? invalid(`unknown error class ${name}.`)
        const message = text(record.m, "an error message")
        if (name === "DOMException" && typeof DOMException !== "undefined") {
          return new DOMException(message, record.n === undefined ? "Error" : text(record.n, "an error name"))
        }
        const made = Object.create(ctor.prototype) as Error
        Object.defineProperty(made, "message", {
          value: message,
          writable: true,
          configurable: true,
          enumerable: false,
        })
        return made
      }
      case "HostAbortSignal": {
        const hosts = this.env.hosts ?? invalid("an AbortSignal is saved, and this runtime has no host globals.")
        const signalFor = hosts.signalFor ?? invalid("this runtime cannot restore a host AbortSignal.")
        const signal = this.value(record.s)
        if (!(signal instanceof AbortSignalObj)) return invalid(`record ${id} names no AbortSignal.`)
        this.hostSignals.push(signal)
        return signalFor(signal)
      }
      case "Date": {
        const time = this.value(record.v)
        return new Date(typeof time === "number" ? time : invalid(`record ${id} is not a time.`))
      }
      case "RegExp":
        return new RegExp(text(record.s, "a pattern"), text(record.f, "flags"))
      case "URL":
        return new URL(text(record.h, "a URL"))
      case "URLSearchParams": {
        if (record.o === undefined) return new URLSearchParams(text(record.s, "search params"))
        const owner = this.value(record.o)
        return owner instanceof URL ? owner.searchParams : invalid(`record ${id} names no URL.`)
      }
      case "Headers": {
        const entries = list(record.e, "headers").map((entry) => {
          const pair = list(entry, "a header")
          return [text(pair[0], "a header name"), text(pair[1], "a header value")] as [string, string]
        })
        return new Headers(entries)
      }
      case "ArrayBuffer":
        return fromBase64(text(record.d, "bytes")).buffer
      case "TextDecoder":
        return new TextDecoder("utf-8", { fatal: record.f === true, ignoreBOM: record.i === true })
    }
    const spec = this.classSpec(record.t)
    if (spec.name === "Native") return invalid("a native is saved only by name.")
    if (spec.anchor !== undefined) return this.anchor(spec.anchor, spec.ctor)
    return Object.create(spec.ctor.prototype)
  }

  private anchor(name: string, ctor: Function): object {
    const anchor = this.env.anchor(name)
    if (anchor === undefined || anchor.constructor !== ctor) return invalid(`unknown anchor ${name}.`)
    return anchor
  }

  private classSpec(name: unknown): ClassSpec {
    return this.specs.byName.get(text(name, "a class")) ?? invalid(`unknown record kind ${String(name)}.`)
  }

  fill(id: number): void {
    if (this.filled[id]) return
    this.filled[id] = true
    const record = this.at(id)
    const target = this.shell(id) as { [field: string]: unknown }
    switch (record.t) {
      case "Array": {
        const array = target as unknown as Array<unknown>
        if (record.r !== undefined) {
          const raw = this.value(record.r)
          if (!Array.isArray(raw)) invalid("a template's raw strings are not a list.")
          Object.defineProperty(array, "raw", { value: raw })
        }
        if (record.v === undefined) {
          const length = count(record.l, "an array length")
          if (length > 4_294_967_295) invalid("an array is too long.")
          array.length = length
          const entries = list(record.s, "a sparse array")
          for (let at = 0; at < entries.length; at += 2) {
            const index = count(entries[at], "an array index")
            if (index >= length) invalid("an array index is past its length.")
            array[index] = this.value(entries[at + 1])
          }
          return
        }
        const items = list(record.v, "an array")
        items.forEach((item, at) => {
          if (Array.isArray(item) && item[0] === "h") return
          array[at] = this.value(item)
        })
        array.length = items.length
        return
      }
      case "Object":
      case "Error": {
        const entries = list(record.e, record.t === "Error" ? "an error" : "an object")
        for (let at = 0; at < entries.length; at += 2) {
          const rawKey = entries[at]
          const key = typeof rawKey === "number" ? this.interned(rawKey) : text(rawKey, "a key")
          if (record.t === "Error" && forbidden.has(key)) invalid(`an error field is named ${key}.`)
          Object.defineProperty(target, key, {
            value: this.value(entries[at + 1]),
            writable: true,
            enumerable: true,
            configurable: true,
          })
        }
        if (target instanceof HostFailure) this.resets.push(() => checkLocated(target))
        return
      }
      case "Map": {
        const map = target as unknown as Map<unknown, unknown>
        if (record.a !== undefined) map.clear()
        const entries = list(record.e, "a map")
        for (let at = 0; at < entries.length; at += 2) map.set(this.value(entries[at]), this.value(entries[at + 1]))
        return
      }
      case "Set": {
        const set = target as unknown as Set<unknown>
        for (const item of list(record.e, "a set")) set.add(this.value(item))
        return
      }
      case "@":
        this.fillClass(target, record, this.classSpec(record.c), true)
        // Changed before it was saved, so it stays changed: a later save records it again.
        return changed(target as unknown as Obj)
      case "LostNative": {
        this.fillClass(target, record, hostFunction, false)
        const native = target as unknown as {
          tag: string
          call: unknown
          construct: unknown
          callback: boolean
          wantsSite: boolean
        }
        const name = functionName(target as unknown as Obj)
        native.tag = "Function"
        native.call = (_: unknown, __: unknown, site: AstNode | undefined) => {
          throw lostError(`The function ${name}`, site)
        }
        native.construct = undefined
        native.callback = true
        native.wantsSite = true
        return
      }
      case "HostFunction":
        this.fillClass(target, record, hostFunction, false)
        this.hostFunctions.push([target as unknown as Native, record])
        return
      case "HostAbortSignal":
      case "HostValue":
      case "Interruption":
      case "Date":
      case "RegExp":
      case "URL":
      case "URLSearchParams":
      case "Headers":
      case "ArrayBuffer":
      case "TextDecoder":
        return
    }
    if (isView(record.t)) return
    const spec = this.classSpec(record.t)
    this.fillClass(target, record, spec, false)
  }

  private fillClass(
    target: { [field: string]: unknown },
    record: { readonly [field: string]: unknown },
    spec: ClassSpec,
    named: boolean,
    only?: ReadonlyArray<string>,
  ): void {
    const fields = only ?? spec.fields
    const values = list(record.f, `the fields of a ${spec.name}`)
    if (values.length !== fields.length) invalid(`a ${spec.name} has ${values.length} fields, not ${fields.length}.`)
    if (spec.obj || named) this.fillObj(target as unknown as Obj, record)
    if (spec.constants !== undefined) for (const [key, value] of constantsOf(spec)) target[key] = value
    for (let at = 0; at < fields.length; at++) {
      const value = values[at]
      if (Array.isArray(value) && value[0] === "-") delete target[fields[at]!]
      else target[fields[at]!] = this.value(value)
    }
    const reset = spec.reset
    if (reset !== undefined) this.resets.push(() => reset(target as never))
  }

  finish(): void {
    for (const reset of this.resets) reset()
    this.checkMemory()
    if (this.hostSignals.length > 0) {
      const sync = this.env.hosts?.syncSignal
      for (const signal of this.hostSignals) sync?.(signal)
    }
    if (this.hostFunctions.length === 0) return
    const hosts =
      this.env.hosts ?? invalid("a function a host function returned is saved, and this runtime has no host globals.")
    for (const [target, record] of this.hostFunctions) {
      const owner = text(record.e, "a host function")
      const path = list(record.k, "a path").map((key) =>
        typeof key === "number" ? count(key, "a path index") : text(key, "a path key"),
      )
      hosts.rewrap(target, {
        owner,
        root: this.hostValue(hosts, record.h, owner),
        path,
        label: text(record.l, "a label"),
      })
    }
  }

  // A typed array's prototype is its kind's (or Buffer's), and memory a typed array holds without a buffer object is
  // all of an ArrayBuffer nothing else holds: otherwise reading its `buffer` would alias other memory.
  private checkMemory(): void {
    const held = new Set<ArrayBuffer>()
    const hold = (memory: ArrayBuffer) => {
      if (held.has(memory)) invalid("two objects hold the same memory as their own.")
      held.add(memory)
    }
    for (const shell of this.shells) {
      if (shell instanceof ArrayBufferObj) hold(shell.data)
      if (!(shell instanceof TypedArrayObj)) continue
      const kind = shell instanceof BufferObj ? "Buffer" : shell.tag
      if (shell.proto !== this.env.named(`${kind}.prototype`)) invalid("a typed array's prototype is not its kind's.")
      if (shell.buffer !== undefined) continue
      const array = shell.array
      if (array.byteOffset !== 0 || array.byteLength !== array.buffer.byteLength) {
        invalid("a typed array without a buffer views part of one.")
      }
      hold(array.buffer as ArrayBuffer)
    }
  }

  // A value a host function returned, given back once by its `snapshot.decode` from the data it saved.
  private hostValue(hosts: HostBridge, ref: unknown, owner: string): object {
    const id =
      Array.isArray(ref) && ref[0] === "r" ? count(ref[1], "a record id") : invalid("a host value is not a record.")
    const known = this.hostValues.get(id)
    if (known !== undefined) return known
    const record = id < this.records.length ? this.at(id) : invalid(`record ${id} does not exist.`)
    if (record.t !== "HostValue" || record.e !== owner) invalid(`record ${id} is not a value of ${owner}.`)
    const root = hosts.decode(owner, this.value(record.d))
    this.hostValues.set(id, root)
    return root
  }

  // An object's prototype, extensibility, and properties. A native accessor half comes back as its companion's closure.
  private fillObj(target: Obj, record: { readonly [field: string]: unknown }): void {
    const proto = record.p === null ? null : this.value(record.p)
    if (proto !== null && !(proto instanceof Obj)) invalid("a prototype is not an object.")
    if (typeof record.x !== "boolean") invalid("an object's extensibility is not a boolean.")
    const entries = list(record.o, "an object's properties")
    const props = new Map<string | symbol, Slot>()
    let programAccessors = false
    let rescanAccessors = false
    for (let at = 0; at < entries.length; at += 3) {
      const raw = entries[at]
      const key = typeof raw === "string" ? raw : typeof raw === "number" ? this.interned(raw) : this.value(raw)
      if (typeof key !== "string" && typeof key !== "symbol") invalid("a property key is not a string or symbol.")
      // Encoders emit unique keys, but a forged record can overwrite a program accessor with another kind of slot.
      if (programAccessors && props.has(key as string | symbol)) rescanAccessors = true
      const flags = count(entries[at + 2], "property flags")
      const enumerable = (flags & 2) !== 0
      const configurable = (flags & 4) !== 0
      if ((flags & 8) !== 0) {
        const halves = list(entries[at + 1], "an accessor's halves")
        if (halves.length !== 2) invalid(`the accessor ${String(key)} does not have two halves.`)
        const half = (data: unknown) => {
          const fn = this.value(data)
          if (fn !== undefined && !(fn instanceof Callable)) invalid(`the accessor ${String(key)} is not a function.`)
          return accessorHalf(fn as Callable | undefined)
        }
        const slot = {
          get: half(halves[0]) as Getter | Callable | undefined,
          set: half(halves[1]) as Setter | Callable | undefined,
          enumerable,
          configurable,
        }
        props.set(key as string | symbol, slot)
        if (isProgramAccessor(slot)) programAccessors = true
        continue
      }
      if ((flags & 16) !== 0) {
        const trace = entries[at + 1]
        if (!(target instanceof ErrorObj) || (trace !== "" && !isTrace(trace)))
          return invalid(`the stack ${String(key)} is not an error's.`)
        const slot = new StackSlot(target, trace)
        slot.writable = (flags & 1) !== 0
        slot.enumerable = enumerable
        slot.configurable = configurable
        props.set(key as string | symbol, slot)
        continue
      }
      props.set(key as string | symbol, {
        value: this.value(entries[at + 1]) as Value,
        writable: (flags & 1) !== 0,
        enumerable,
        configurable,
      })
    }
    const writable = target as unknown as {
      props: Map<string | symbol, Slot>
      proto: Obj | null
      extensible: boolean
      intrinsic: number
      hasProgramAccessors: boolean
    }
    writable.intrinsic ??= 0
    writable.props = props
    writable.hasProgramAccessors = rescanAccessors
      ? [...props.values()].some(isProgramAccessor)
      : programAccessors
    writable.extensible = record.x as boolean
    writable.proto = proto as Obj | null
  }

  value(value: unknown): unknown {
    switch (typeof value) {
      case "string":
      case "boolean":
        return value
      case "number":
        return Number.isFinite(value) ? value : invalid("a number is not finite.")
    }
    if (value === null) return null
    if (!Array.isArray(value)) return invalid("a value is neither JSON data nor a tag.")
    switch (value[0]) {
      case "u":
        return undefined
      case "n":
        switch (value[1]) {
          case "NaN":
            return Number.NaN
          case "Infinity":
            return Number.POSITIVE_INFINITY
          case "-Infinity":
            return Number.NEGATIVE_INFINITY
          case "-0":
            return -0
        }
        return invalid(`unknown number ${String(value[1])}.`)
      case "b": {
        const digits = text(value[1], "a BigInt")
        const magnitude = digits.startsWith("-") ? digits.slice(1) : digits
        if (!/^[\da-f]+$/.test(magnitude) || magnitude.length > MAX_BIGINT_BITS / 4) {
          return invalid(`malformed BigInt ${digits.slice(0, 64)}.`)
        }
        const n = BigInt(`0x${magnitude}`)
        return magnitude === digits ? n : -n
      }
      case "s":
        return symbols.get(text(value[1], "a symbol")) ?? invalid(`unknown symbol ${String(value[1])}.`)
      case "x":
        return this.env.external?.(value[1] as Json) ?? invalid(`unknown external value ${JSON.stringify(value[1])}.`)
      case "i": {
        const name = text(value[1], "a built-in name")
        let named = this.named.get(name)
        if (named === undefined) {
          named = this.env.named(name) ?? invalid(`this runtime has no built-in or host global named ${name}.`)
          this.named.set(name, named)
        }
        return named
      }
      case "a":
        return (
          this.env.node(text(value[1], "a source"), count(value[2], "a node index")) ??
          invalid(`no node ${String(value[2])} in source ${String(value[1])}.`)
        )
      case "$":
        return this.interned(value[1])
      case "r": {
        const id = count(value[1], "a record id")
        if (id >= this.records.length) invalid(`record ${id} does not exist.`)
        return this.shell(id)
      }
    }
    return invalid(`unknown tag ${String(value[0])}.`)
  }
}

// What a host function's `snapshot.encode` gives must be plain data the codec copies and hands back to `decode`: JSON
// values and Uint8Arrays. Views (such as a `Buffer` slice on a shared slab) are copied into standalone `Uint8Array`s.
const plainData = (data: unknown, owner: string, seen: Set<object>): unknown => {
  if (data === null || typeof data === "string" || typeof data === "boolean") return data
  if (typeof data === "number" && Number.isFinite(data)) return data
  if (data instanceof Uint8Array) {
    return data.constructor === Uint8Array && data.byteOffset === 0 && data.byteLength === data.buffer.byteLength
      ? data
      : new Uint8Array(data)
  }
  const fail = (what: string): never => {
    throw new SnapshotError(
      `The host function ${owner} saved a value it returned as data holding ${what}; snapshot.encode must give plain data (JSON values and Uint8Arrays).`,
    )
  }
  if (typeof data !== "object") {
    return fail(data === undefined ? "undefined" : typeof data === "number" ? String(data) : `a ${typeof data}`)
  }
  if (seen.has(data)) return fail("a circular reference")
  const proto = Object.getPrototypeOf(data)
  if (!Array.isArray(data) && proto !== Object.prototype && proto !== null) {
    const name = (data as { constructor?: { name?: string } }).constructor?.name ?? "object"
    return fail(`${/^[AEIOU]/.test(name) ? "an" : "a"} ${name}`)
  }
  seen.add(data)
  if (Array.isArray(data)) {
    const out = data.map((item) => plainData(item, owner, seen))
    seen.delete(data)
    return out
  }
  const out: { [key: string]: unknown } = proto === null ? Object.create(null) : {}
  for (const [key, item] of Object.entries(data)) out[key] = plainData(item, owner, seen)
  seen.delete(data)
  return out
}

const functionName = (fn: Obj): string => {
  const slot = fn.props.get("name")
  return slot !== undefined && "value" in slot && typeof slot.value === "string" && slot.value !== ""
    ? slot.value
    : "(anonymous)"
}

// For engines without `Uint8Array.prototype.toBase64` and `Uint8Array.fromBase64`; they write and read the same text.
export const base64Loop = (bytes: Uint8Array): string => {
  let binary = ""
  for (let at = 0; at < bytes.length; at += 0x8000) binary += String.fromCharCode(...bytes.subarray(at, at + 0x8000))
  return btoa(binary)
}

export const fromBase64Loop = (encoded: string): Uint8Array => {
  const binary = atob(encoded)
  const bytes = new Uint8Array(binary.length)
  for (let at = 0; at < binary.length; at++) bytes[at] = binary.charCodeAt(at)
  return bytes
}

const builtinBase64 = typeof Uint8Array.prototype.toBase64 === "function" && typeof Uint8Array.fromBase64 === "function"

export const base64 = builtinBase64 ? (bytes: Uint8Array): string => bytes.toBase64() : base64Loop

export const fromBase64 = builtinBase64 ? (encoded: string): Uint8Array => Uint8Array.fromBase64(encoded) : fromBase64Loop
