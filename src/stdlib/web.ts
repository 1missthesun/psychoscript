import { fn, methods } from "../runtime/native.js"
import { withReads } from "../runtime/callback.js"
import { typeError } from "../runtime/model.js"
import {
  define,
  entries,
  get,
  getOwn,
  hasOwn,
  hasPrototype,
  hidden,
  isRuntimeReference,
  Arr,
  ArrayBufferObj,
  hostKind,
  typedArray,
  TypedArrayObj,
  DataViewObj,
  DateObj,
  ErrorObj,
  HostNamespace,
  MapObj,
  Obj,
  RegExpObj,
  SetObj,
  WeakMapObj,
  WeakSetObj,
  coerceToString,
  type Value,
} from "../runtime/objects.js"
import { createErrorValue, isErrorType } from "../runtime/intrinsics.js"
import { describeValue } from "../runtime/references.js"
import type { Interpreter } from "../runtime/interpreter.js"

// WebIDL DOMString conversion: a missing argument is a TypeError, anything else stringifies. Invalid input is a
// TypeError as well; browsers throw a DOMException named InvalidCharacterError, which psychoscript does not have.
export const base64Global = <R>(ctx: Interpreter<R>, name: "atob" | "btoa") =>
  fn(ctx.builtins, name, 1, (_, args) => {
    if (args.length === 0) throw typeError(`${name} requires 1 argument (a string)`)
    const input = coerceToString(args[0])
    try {
      return name === "atob" ? atob(input) : btoa(input)
    } catch {
      throw typeError("The string contains invalid characters.")
    }
  })

// HTML structured clone over psychoscript's data kinds. Shared references survive through the memo; prototypes and
// frozen state do not, as in JS. Without a DOMException, DataCloneError is a TypeError carrying that prefix.
export const structuredCloneGlobal = <R>(ctx: Interpreter<R>) =>
  fn(ctx.builtins, "structuredClone", 1, (_, args) => {
    if (args.length === 0) throw typeError("structuredClone requires 1 argument")
    const builtins = ctx.builtins
    const memo = new Map<Obj, Obj>()
    const memories = new Map<ArrayBuffer, ArrayBuffer>()
    const memory = (data: ArrayBuffer) => {
      let copy = memories.get(data)
      if (copy === undefined) memories.set(data, (copy = data.slice(0)))
      return copy
    }
    const clone = (value: Value): Value => {
      if (typeof value === "symbol" || value instanceof HostNamespace) {
        throw typeError(`DataCloneError: ${describeValue(value)} could not be cloned.`)
      }
      if (!(value instanceof Obj)) return value
      const seen = memo.get(value)
      if (seen !== undefined) return seen
      const remember = <T extends Obj>(copy: T): T => {
        memo.set(value, copy)
        return copy
      }
      if (value instanceof MapObj) {
        const copy = remember(new MapObj(builtins.Map))
        for (const [key, item] of value.map) copy.map.set(clone(key), clone(item))
        return copy
      }
      if (value instanceof SetObj) {
        const copy = remember(new SetObj(builtins.Set))
        for (const item of value.set.liveKeys()) copy.set.add(clone(item))
        return copy
      }
      if (value instanceof DateObj) return remember(new DateObj(builtins.Date, value.time))
      if (value instanceof RegExpObj) {
        return remember(new RegExpObj(builtins.RegExp, value.source, value.flags))
      }
      // Views keep sharing memory in the copy: each buffer is copied once.
      if (value instanceof ArrayBufferObj) return remember(new ArrayBufferObj(builtins.ArrayBuffer, memory(value.data)))
      if (value instanceof TypedArrayObj) {
        const array = value.array
        const copy = new (hostKind(value.tag))(memory(value.memory), array.byteOffset, array.length)
        const buffer = value.buffer === undefined ? undefined : (clone(value.buffer) as ArrayBufferObj)
        return remember(typedArray(builtins[value.tag], copy, buffer))
      }
      if (value instanceof DataViewObj) {
        const buffer = clone(value.buffer) as ArrayBufferObj
        return remember(
          new DataViewObj(
            builtins.DataView,
            new DataView(buffer.data, value.view.byteOffset, value.view.byteLength),
            buffer,
          ),
        )
      }
      if (value instanceof ErrorObj) {
        const name = get(value, "name")
        const message = get(value, "message")
        const isDom = hasPrototype(value, builtins.DOMException)
        const copy = remember(
          createErrorValue(
            isDom ? builtins.DOMException : builtins[typeof name === "string" && isErrorType(name) ? name : "Error"],
            message === undefined ? undefined : coerceToString(message),
          ),
        )
        if (isDom) define(copy, "name", name === undefined ? "Error" : coerceToString(name), hidden)
        const stack = getOwn(value, "stack")
        if (typeof stack === "string") define(copy, "stack", stack, hidden)
        if (hasOwn(value, "cause")) define(copy, "cause", clone(getOwn(value, "cause")), hidden)
        return copy
      }
      if (isRuntimeReference(value) || value instanceof WeakMapObj || value instanceof WeakSetObj) {
        throw typeError(`DataCloneError: ${describeValue(value)} could not be cloned.`)
      }
      const copy = remember(
        value instanceof Arr ? new Arr(builtins.Array, new Array(value.items.length)) : new Obj(builtins.Object),
      )
      for (const [key, item] of entries(value)) define(copy, key, clone(item))
      return copy
    }
    return withReads(() => {
      memo.clear()
      memories.clear()
      return clone(args[0])
    })
  })

export const cryptoGlobal = <R>(ctx: Interpreter<R>) => {
  const object = new Obj(ctx.builtins.Object)
  methods(ctx.builtins, object, [
    ["randomUUID", 0, () => crypto.randomUUID()],
    [
      "getRandomValues",
      1,
      (_, args) => {
        const target = args[0]
        if (!(target instanceof TypedArrayObj) || /^Float/.test(target.tag)) {
          const expected = target instanceof TypedArrayObj ? "an integer typed array" : "a Uint8Array"
          throw typeError(`crypto.getRandomValues expects ${expected}, received ${describeValue(target)}.`)
        }
        crypto.getRandomValues(target.array as Uint8Array)
        return args[0]
      },
    ],
  ])
  return object
}
