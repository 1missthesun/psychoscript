import { checkArrayLength, checkStringLength, MAX_ARRAY_LENGTH } from "../runtime/limits.js"
import {
  constructor,
  iteratorMethods,
  type Method,
  methods,
  prototypeFrom,
  receiver,
  requiresNew,
} from "../runtime/native.js"
import { IteratorSymbol, rangeError, typeError } from "../runtime/model.js"
import {
  ArrayBufferObj,
  Bytes,
  DataViewObj,
  define,
  defineAccessor,
  frozen,
  get,
  hidden,
  Native,
  Obj,
  coerceToInteger,
  coerceToNumber,
  coerceToString,
  type Value,
} from "../runtime/objects.js"
import { Invoke } from "../runtime/signals.js"
import { requireCallback, withPrimitives, withReads } from "../runtime/callback.js"
import type { Interpreter } from "../runtime/interpreter.js"
import { sortArray } from "./array.js"
import { toBigInt } from "./number.js"

const MAX_INDEX = 2 ** 53 - 1

/** ToNumber on each value, in order, after ToPrimitive (which may call program code; see `withPrimitives`). */
const numbers = (values: Array<Value>, body: (numbers: Array<number>) => ReturnType<typeof withPrimitives>) =>
  withPrimitives("number", values, (primitives) => body(primitives.map(coerceToNumber)), true)

/** ToIntegerOrInfinity on a number. */
const integer = (value: number): number => (Number.isNaN(value) ? 0 : Math.trunc(value) + 0)

/** ToIndex on a number: a RangeError for a negative or unsafe one. */
const toIndex = (value: number, what: string): number => {
  const index = integer(value)
  if (index < 0 || index > MAX_INDEX) throw rangeError(`Invalid ${what}: ${String(value)}`)
  return index
}

/** A relative index (`slice`) clamped to `[0, length]`; `undefined` stands for `fallback`. */
const relative = (raw: Value, value: number, length: number, fallback: number): number => {
  if (raw === undefined) return fallback
  const index = integer(value)
  return index < 0 ? Math.max(length + index, 0) : Math.min(index, length)
}

// InitializeTypedArrayFromArrayBuffer: a view that shares the buffer's memory.
const viewOf = (buffer: ArrayBufferObj, args: Array<Value>, proto: Obj) =>
  numbers([args[1]], ([rawOffset]) => {
    const offset = toIndex(rawOffset!, "typed array offset")
    return numbers([args[2]], ([rawLength]) => {
      const length = args[2] === undefined ? undefined : toIndex(rawLength!, "typed array length")
      const available = buffer.data.byteLength
      if (length === undefined && offset > available) {
        throw rangeError(`Start offset ${offset} is outside the bounds of the buffer`)
      }
      const bytes = length ?? available - offset
      if (offset + bytes > available) throw rangeError(`Invalid typed array length: ${bytes}`)
      return new Bytes(proto, new Uint8Array(buffer.data, offset, bytes), buffer)
    })
  })

/** The typed array kinds. */
type Kind = "Uint8Array"

/**
 * The bytes a Uint8Array, array, or other iterable of numbers describes, read in the prelude: a new Uint8Array with
 * prototype `into`, or set into the Uint8Array `into` at `offset`. The host array clamps each value.
 */
const collectBytes = <R>(
  ctx: Interpreter<R>,
  source: Value,
  name: string,
  into: Obj,
  offset: number,
  mapper?: Value,
  thisArg?: Value,
) => {
  const callback = mapper === undefined ? undefined : requireCallback(mapper, name)
  if (source instanceof Bytes && callback === undefined) return finishBytes(new Uint8Array(source.bytes), into, offset)
  return new Invoke(
    ctx.prelude.fn("collectBytes"),
    undefined,
    [source, name, callback, thisArg, into, offset],
    undefined,
  )
}

export const finishBytes = (bytes: Uint8Array, into: Obj, offset: number): Value => {
  if (!(into instanceof Bytes)) return new Bytes(into, bytes)
  if (!Number.isInteger(offset) || offset < 0 || bytes.length + offset > into.bytes.length) {
    throw rangeError("Uint8Array.set: the source does not fit at that offset.")
  }
  into.bytes.set(bytes, offset)
  return undefined
}

const constructBytes = <R>(ctx: Interpreter<R>, kind: Kind, args: Array<Value>, proto: Obj) => {
  const source = args[0]
  if (source instanceof ArrayBufferObj) return viewOf(source, args, proto)
  if (source !== null && typeof source === "object") return collectBytes(ctx, source, `new ${kind}(...)`, proto, 0)
  // ToIndex: fractions truncate and NaN is 0.
  const length = source === undefined ? 0 : Math.trunc(coerceToNumber(source)) || 0
  if (!Number.isFinite(length) || length < 0) throw rangeError(`Invalid typed array length: ${coerceToString(source)}`)
  checkArrayLength(length)
  return new Bytes(proto, new Uint8Array(length))
}

/** A typed array kind's own static and prototype methods, beyond the ones every kind has. */
type KindMethods = { readonly statics: ReadonlyArray<Method>; readonly methods: ReadonlyArray<Method> }

/** A typed array constructor and its prototype: the methods every kind has, with `own` after them. */
export const typedArrayGlobal = <R>(ctx: Interpreter<R>, kind: Kind, own: KindMethods): Native => {
  const builtins = ctx.builtins
  const proto = builtins[kind]
  const wrap = (bytes: Uint8Array) => new Bytes(proto, bytes)
  const ctor = constructor(builtins, proto, {
    name: kind,
    length: 3,
    call: requiresNew(kind),
    construct: (args, newTarget) => constructBytes(ctx, kind, args, prototypeFrom(newTarget, proto)),
  })
  methods(builtins, ctor, [
    ["from", 1, (_, args) => collectBytes(ctx, args[0], `${kind}.from`, proto, 0, args[1], args[2])],
    ["of", 0, (_, args) => wrap(Uint8Array.from(args, coerceToNumber))],
    ...own.statics,
  ])
  define(ctor, "BYTES_PER_ELEMENT", 1, frozen)
  define(proto, "BYTES_PER_ELEMENT", 1, frozen)

  const self = (thisValue: Value, name: string) => receiver(Bytes, thisValue, `${kind}.prototype.${name}`)
  const optNumber = (value: Value): number | undefined => (value === undefined ? undefined : coerceToInteger(value))
  // Uint8Array cannot contain NaN, so non-number search values never match a byte.
  const search = (value: Value) => (typeof value === "number" ? value : NaN)
  defineAccessor(proto, "buffer", (thisValue) => self(thisValue, "buffer").bufferObj(builtins))
  defineAccessor(proto, "length", (thisValue) => self(thisValue, "length").bytes.length)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").bytes.byteLength)
  defineAccessor(proto, "byteOffset", (thisValue) => self(thisValue, "byteOffset").bytes.byteOffset)
  methods(builtins, proto, [
    ["at", 1, (thisValue, args) => self(thisValue, "at").bytes.at(optNumber(args[0]) ?? 0)],
    [
      "slice",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "slice")
        return target.derive(builtins, target.bytes.slice(optNumber(args[0]), optNumber(args[1])))
      },
    ],
    // A view on the same memory, as in JS: writes through one are visible through the other.
    [
      "subarray",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "subarray")
        const view = target.bytes.subarray(optNumber(args[0]), optNumber(args[1]))
        return target.view(builtins, view.byteOffset - target.bytes.byteOffset, view.length)
      },
    ],
    [
      "set",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "set")
        return collectBytes(ctx, args[0], `${kind}.set`, target, optNumber(args[1]) ?? 0)
      },
    ],
    [
      "fill",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "fill")
        target.bytes.fill(coerceToNumber(args[0]), optNumber(args[1]), optNumber(args[2]))
        return target
      },
    ],
    [
      "reverse",
      0,
      (thisValue) => {
        const target = self(thisValue, "reverse")
        target.bytes.reverse()
        return target
      },
    ],
    [
      "sort",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "sort")
        // Without a comparator, typed arrays sort numerically rather than by string.
        if (args[0] === undefined) {
          target.bytes.sort()
          return target
        }
        return sortArray(ctx, target, args[0], `${kind}.sort`)
      },
    ],
    [
      "toSorted",
      1,
      (thisValue, args) => {
        const copy = wrap(self(thisValue, "toSorted").bytes.slice())
        if (args[0] === undefined) {
          copy.bytes.sort()
          return copy
        }
        return sortArray(ctx, copy, args[0], `${kind}.toSorted`)
      },
    ],
    ["toReversed", 0, (thisValue) => wrap(self(thisValue, "toReversed").bytes.toReversed())],
    [
      "with",
      2,
      (thisValue, args) => {
        const bytes = self(thisValue, "with").bytes
        const index = optNumber(args[0]) ?? 0
        const resolved = index < 0 ? bytes.length + index : index
        // The value is converted before the index is checked, as in JS.
        const value = coerceToNumber(args[1])
        if (resolved < 0 || resolved >= bytes.length) throw rangeError(`${kind}.with index is out of range.`)
        return wrap(bytes.with(resolved, value))
      },
    ],
    [
      "copyWithin",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "copyWithin")
        target.bytes.copyWithin(optNumber(args[0]) ?? 0, optNumber(args[1]) ?? 0, optNumber(args[2]))
        return target
      },
    ],
    ["indexOf", 1, (thisValue, args) => self(thisValue, "indexOf").bytes.indexOf(search(args[0]), optNumber(args[1]))],
    [
      "lastIndexOf",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "lastIndexOf").bytes
        return args.length < 2
          ? target.lastIndexOf(search(args[0]))
          : target.lastIndexOf(search(args[0]), optNumber(args[1]))
      },
    ],
    [
      "includes",
      1,
      (thisValue, args) => self(thisValue, "includes").bytes.includes(search(args[0]), optNumber(args[1])),
    ],
    [
      "join",
      1,
      (thisValue, args) => {
        const joined = self(thisValue, "join").bytes.join(args[0] === undefined ? "," : coerceToString(args[0]))
        checkStringLength(joined.length)
        return joined
      },
    ],
    ["toString", 0, (thisValue) => self(thisValue, "toString").bytes.join(",")],
    ...own.methods,
    ...iteratorMethods(builtins, self),
    // The callback methods are the prelude's.
  ])
  define(proto, IteratorSymbol, get(proto, "values"), hidden)
  return ctor
}

export const arrayBufferGlobal = <R>(ctx: Interpreter<R>): Native => {
  const builtins = ctx.builtins
  const proto = builtins.ArrayBuffer
  const ctor = constructor(builtins, proto, {
    name: "ArrayBuffer",
    length: 1,
    call: requiresNew("ArrayBuffer"),
    construct: (args, newTarget) =>
      numbers([args[0]], ([raw]) => {
        const length = toIndex(raw!, "array buffer length")
        return withReads(() => {
          const options = args[1]
          if (options instanceof Obj && get(options, "maxByteLength") !== undefined) {
            throw typeError("Resizable ArrayBuffers (maxByteLength) are not supported.")
          }
          if (length > MAX_ARRAY_LENGTH) throw rangeError("Array buffer allocation failed")
          return new ArrayBufferObj(prototypeFrom(newTarget, proto), new ArrayBuffer(length))
        })
      }),
  })
  methods(builtins, ctor, [["isView", 1, (_, args) => args[0] instanceof Bytes || args[0] instanceof DataViewObj]])
  const self = (thisValue: Value, name: string) => receiver(ArrayBufferObj, thisValue, `ArrayBuffer.prototype.${name}`)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").data.byteLength)
  defineAccessor(proto, "maxByteLength", (thisValue) => self(thisValue, "maxByteLength").data.byteLength)
  defineAccessor(proto, "resizable", (thisValue) => (self(thisValue, "resizable"), false))
  defineAccessor(proto, "detached", (thisValue) => (self(thisValue, "detached"), false))
  methods(builtins, proto, [
    [
      "slice",
      2,
      (thisValue, args) => {
        const data = self(thisValue, "slice").data
        return numbers([args[0], args[1]], ([start, end]) => {
          const length = data.byteLength
          const first = relative(args[0], start!, length, 0)
          const final = relative(args[1], end!, length, length)
          return new ArrayBufferObj(builtins.ArrayBuffer, data.slice(first, Math.max(first, final)))
        })
      },
    ],
  ])
  return ctor
}

// The DataView element types and their sizes in bytes.
const viewTypes = [
  ["Int8", 1],
  ["Uint8", 1],
  ["Int16", 2],
  ["Uint16", 2],
  ["Int32", 4],
  ["Uint32", 4],
  ["Float16", 2],
  ["Float32", 4],
  ["Float64", 8],
  ["BigInt64", 8],
  ["BigUint64", 8],
] as const

type ViewGet = (this: DataView, offset: number, littleEndian: boolean) => number | bigint
type ViewSet = (this: DataView, offset: number, value: number | bigint, littleEndian: boolean) => void

export const dataViewGlobal = <R>(ctx: Interpreter<R>): Native => {
  const builtins = ctx.builtins
  const proto = builtins.DataView
  const ctor = constructor(builtins, proto, {
    name: "DataView",
    length: 1,
    call: requiresNew("DataView"),
    construct: (args, newTarget) => {
      const buffer = args[0]
      if (!(buffer instanceof ArrayBufferObj)) {
        throw typeError("First argument to DataView constructor must be an ArrayBuffer")
      }
      return numbers([args[1]], ([rawOffset]) => {
        const offset = integer(rawOffset!)
        const available = buffer.data.byteLength
        if (offset < 0 || offset > available) {
          throw rangeError(`Start offset ${offset} is outside the bounds of the buffer`)
        }
        return numbers([args[2]], ([rawLength]) => {
          const length = args[2] === undefined ? available - offset : integer(rawLength!)
          if (length < 0 || offset + length > available) throw rangeError(`Invalid DataView length ${length}`)
          return new DataViewObj(prototypeFrom(newTarget, proto), new DataView(buffer.data, offset, length), buffer)
        })
      })
    },
  })
  const self = (thisValue: Value, name: string) => receiver(DataViewObj, thisValue, `DataView.prototype.${name}`)
  defineAccessor(proto, "buffer", (thisValue) => self(thisValue, "buffer").buffer)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").view.byteLength)
  defineAccessor(proto, "byteOffset", (thisValue) => self(thisValue, "byteOffset").view.byteOffset)
  const outside = "Offset is outside the bounds of the DataView"
  // GetViewValue and SetViewValue: the index and value convert before the bounds are checked.
  const index = (raw: number) => {
    const at = integer(raw)
    if (at < 0 || at > MAX_INDEX) throw rangeError(outside)
    return at
  }
  const inBounds = (target: DataViewObj, at: number, size: number) => {
    if (at + size > target.view.byteLength) throw rangeError(outside)
    return at
  }
  methods(
    builtins,
    proto,
    viewTypes.flatMap(([type, size]) => {
      const read = DataView.prototype[`get${type}`] as ViewGet
      const write = DataView.prototype[`set${type}`] as ViewSet
      const convert = type.startsWith("Big") ? toBigInt : coerceToNumber
      return [
        [
          `get${type}`,
          1,
          (thisValue, args) => {
            const target = self(thisValue, `get${type}`)
            return numbers([args[0]], ([raw]) => {
              const at = index(raw!)
              return read.call(target.view, inBounds(target, at, size), Boolean(args[1]))
            })
          },
        ],
        [
          `set${type}`,
          2,
          (thisValue, args) => {
            const target = self(thisValue, `set${type}`)
            return numbers([args[0]], ([raw]) => {
              const at = index(raw!)
              return withPrimitives("number", [args[1]], ([value]) => {
                const converted = convert(value)
                write.call(target.view, inBounds(target, at, size), converted, Boolean(args[2]))
                return undefined
              })
            })
          },
        ],
      ] as const
    }),
  )
  return ctor
}
