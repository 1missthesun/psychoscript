import { checkArrayLength, MAX_ARRAY_LENGTH } from "../runtime/limits.js"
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
  type HostTypedArray,
  hostKind,
  Native,
  type NativeResult,
  Obj,
  coerceToInteger,
  coerceToNumber,
  coerceToString,
  setElement,
  toElement,
  typedArray,
  type TypedArrayKind,
  TypedArrayObj,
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
const viewOf = (kind: TypedArrayKind, buffer: ArrayBufferObj, args: Array<Value>, proto: Obj) =>
  numbers([args[1]], ([rawOffset]) => {
    const size = hostKind(kind).BYTES_PER_ELEMENT
    const available = buffer.data.byteLength
    const offset = integer(rawOffset!)
    if (offset < 0 || !Number.isFinite(offset)) {
      throw rangeError(`Start offset ${String(rawOffset)} is outside the bounds of the buffer`)
    }
    if (offset % size !== 0) throw rangeError(`start offset of ${kind} should be a multiple of ${size}`)
    return numbers([args[2]], ([rawLength]) => {
      if (args[2] === undefined) {
        if (available % size !== 0) throw rangeError(`byte length of ${kind} should be a multiple of ${size}`)
        if (offset > available) throw rangeError(`Start offset ${offset} is outside the bounds of the buffer`)
      }
      const length = args[2] === undefined ? (available - offset) / size : integer(rawLength!)
      if (length < 0 || offset + length * size > available) {
        throw rangeError(`Invalid typed array length: ${String(rawLength)}`)
      }
      return typedArray(proto, new (hostKind(kind))(buffer.data, offset, length), buffer)
    })
  })

const isBigInt = (kind: TypedArrayKind) => kind === "BigInt64Array" || kind === "BigUint64Array"

/**
 * The elements a typed array, array, iterable or array-like holds, read in the prelude (see `collectBytes`): a new
 * typed array of `kind` with prototype `into`, or set into the typed array `into` at `offset`.
 */
const collect = <R>(
  ctx: Interpreter<R>,
  kind: TypedArrayKind,
  source: Value,
  name: string,
  into: Obj,
  offset: number,
  mapper?: Value,
  thisArg?: Value,
) => {
  const callback = mapper === undefined ? undefined : requireCallback(mapper, name)
  if (source instanceof TypedArrayObj && callback === undefined) return finishElements(source.array, kind, into, offset)
  return new Invoke(
    ctx.prelude.fn("collectBytes"),
    undefined,
    [source, name, callback, thisArg, into, offset, kind],
    undefined,
  )
}

/**
 * A new typed array of `kind` with prototype `into` holding `source` (values, or another typed array's elements), or
 * `source` written into the typed array `into` at `offset`. The host array converts the elements.
 */
export const finishElements = (
  source: HostTypedArray | ReadonlyArray<Value>,
  kind: TypedArrayKind,
  into: Obj,
  offset: number,
): Value => {
  const big = source instanceof BigInt64Array || source instanceof BigUint64Array
  if (!Array.isArray(source) && isBigInt(kind) !== big) {
    throw typeError("Cannot mix BigInt and other types, use explicit conversions")
  }
  const array = Array.isArray(source) ? elementsOf(kind, source) : (source as HostTypedArray)
  if (!(into instanceof TypedArrayObj)) {
    if (array !== source) return typedArray(into, array)
    checkArrayLength(array.length * hostKind(kind).BYTES_PER_ELEMENT)
    return typedArray(into, new (hostKind(kind))(array))
  }
  if (!Number.isInteger(offset) || offset < 0 || array.length + offset > into.array.length) {
    throw rangeError(`${into.tag}.set: the source does not fit at that offset.`)
  }
  into.array.set(array as never, offset)
  return undefined
}

/** A host typed array of `kind` holding `values`, each converted as an element write converts it. */
export const elementsOf = (kind: TypedArrayKind, values: ReadonlyArray<Value>): HostTypedArray => {
  const Kind = hostKind(kind)
  checkArrayLength(values.length * Kind.BYTES_PER_ELEMENT)
  const array = new Kind(values.length)
  values.forEach((value, at) => setElement(array, at, value))
  return array
}

// InitializeTypedArray: from a length, a buffer, another typed array, or the values an object holds.
const construct = <R>(ctx: Interpreter<R>, kind: TypedArrayKind, args: Array<Value>, proto: Obj) => {
  const source = args[0]
  if (source instanceof ArrayBufferObj) return viewOf(kind, source, args, proto)
  if (source !== null && typeof source === "object") return collect(ctx, kind, source, `new ${kind}(...)`, proto, 0)
  // ToIndex: fractions truncate and NaN is 0.
  const length = source === undefined ? 0 : Math.trunc(coerceToNumber(source)) || 0
  if (!Number.isFinite(length) || length < 0) throw rangeError(`Invalid typed array length: ${coerceToString(source)}`)
  const Kind = hostKind(kind)
  checkArrayLength(length * Kind.BYTES_PER_ELEMENT)
  return typedArray(proto, new Kind(length))
}

/** A typed array kind's own static and prototype methods, beyond the ones every kind has. */
type KindMethods = { readonly statics: ReadonlyArray<Method>; readonly methods: ReadonlyArray<Method> }

/**
 * A typed array constructor and its prototype: the methods every kind has, with `own` after them. Uint8Array's take
 * only Uint8Arrays and name Uint8Array in their errors; the other kinds' convert the index arguments of `with` and
 * `copyWithin` through a program `valueOf`, and those and `sort` name %TypedArray%.
 */
export const typedArrayGlobal = <R>(
  ctx: Interpreter<R>,
  kind: TypedArrayKind,
  own: KindMethods = { statics: [], methods: [] },
): Native => {
  const builtins = ctx.builtins
  const proto = builtins[kind]
  const Kind = hostKind(kind)
  const bytes = kind === "Uint8Array"
  const ctor = constructor(builtins, proto, {
    name: kind,
    length: 3,
    call: requiresNew(kind),
    construct: (args, newTarget) => construct(ctx, kind, args, prototypeFrom(newTarget, proto)),
  })
  methods(builtins, ctor, [
    ["from", 1, (_, args) => collect(ctx, kind, args[0], `${kind}.from`, proto, 0, args[1], args[2])],
    ["of", 0, (_, args) => finishElements(args, kind, proto, 0)],
    ...own.statics,
  ])
  define(ctor, "BYTES_PER_ELEMENT", Kind.BYTES_PER_ELEMENT, frozen)
  define(proto, "BYTES_PER_ELEMENT", Kind.BYTES_PER_ELEMENT, frozen)

  const label = bytes ? kind : "TypedArray"
  const self = (thisValue: Value, name: string) =>
    receiver(bytes ? Bytes : TypedArrayObj, thisValue, `${kind}.prototype.${name}`)
  const shared = (thisValue: Value, name: string) =>
    bytes ? self(thisValue, name) : receiver(TypedArrayObj, thisValue, `%TypedArray%.prototype.${name}`)
  const optNumber = (value: Value): number | undefined => (value === undefined ? undefined : coerceToInteger(value))
  // Only a number equals an element, or a BigInt in range for a BigInt kind (the host would wrap one out of range):
  // anything else searches for undefined, never there.
  const search = (tag: TypedArrayKind, value: Value) => {
    if (typeof value === "number" && !isBigInt(tag)) return value
    if (typeof value !== "bigint") return undefined
    const wrapped = tag === "BigInt64Array" ? BigInt.asIntN(64, value) : BigInt.asUintN(64, value)
    return isBigInt(tag) && wrapped === value ? value : undefined
  }
  // A typed array of the receiver's kind (a Buffer's are Uint8Arrays).
  const same = (target: TypedArrayObj, array: HostTypedArray) => typedArray(builtins[target.tag], array)
  // ToIntegerOrInfinity on each argument after ToPrimitive, which may call program code; undefined stays undefined.
  const integers = (args: Array<Value>, body: (values: Array<number | undefined>) => NativeResult) =>
    numbers(args, (converted) =>
      body(converted.map((value, at) => (args[at] === undefined ? undefined : integer(value)))),
    )
  defineAccessor(proto, "buffer", (thisValue) => self(thisValue, "buffer").bufferObj(builtins))
  defineAccessor(proto, "length", (thisValue) => self(thisValue, "length").array.length)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").array.byteLength)
  defineAccessor(proto, "byteOffset", (thisValue) => self(thisValue, "byteOffset").array.byteOffset)
  methods(builtins, proto, [
    ["at", 1, (thisValue, args) => self(thisValue, "at").array.at(optNumber(args[0]) ?? 0)],
    [
      "slice",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "slice")
        return target.derive(builtins, target.array.slice(optNumber(args[0]), optNumber(args[1])))
      },
    ],
    // A view on the same memory, as in JS: writes through one are visible through the other.
    [
      "subarray",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "subarray")
        return target.derive(
          builtins,
          target.array.subarray(optNumber(args[0]), optNumber(args[1])),
          target.bufferObj(builtins),
        )
      },
    ],
    [
      "set",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "set")
        const offset = optNumber(args[1]) ?? 0
        return collect(ctx, target.tag, args[0], `${target.tag}.set`, target, offset)
      },
    ],
    [
      "fill",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "fill")
        target.array.fill(toElement(target.array, args[0]) as never, optNumber(args[1]), optNumber(args[2]))
        return target
      },
    ],
    [
      "reverse",
      0,
      (thisValue) => {
        const target = self(thisValue, "reverse")
        target.array.reverse()
        return target
      },
    ],
    [
      "sort",
      1,
      (thisValue, args) => {
        const target = shared(thisValue, "sort")
        // Without a comparator, typed arrays sort numerically rather than by string.
        if (args[0] === undefined) {
          target.array.sort()
          return target
        }
        return sortArray(ctx, target, args[0], `${label}.sort`)
      },
    ],
    [
      "toSorted",
      1,
      (thisValue, args) => {
        const target = shared(thisValue, "toSorted")
        const copy = same(target, target.array.slice())
        if (args[0] === undefined) {
          copy.array.sort()
          return copy
        }
        return sortArray(ctx, copy, args[0], `${label}.toSorted`)
      },
    ],
    [
      "toReversed",
      0,
      (thisValue) => {
        const target = shared(thisValue, "toReversed")
        return same(target, target.array.toReversed())
      },
    ],
    [
      "with",
      2,
      (thisValue, args) => {
        const target = shared(thisValue, "with")
        const array = target.array
        // The value is converted before the index is checked, as in JS.
        const replace = (index: number, value: Value) => {
          const element = toElement(array, value)
          const resolved = index < 0 ? array.length + index : index
          if (resolved < 0 || resolved >= array.length) {
            throw rangeError(bytes ? `${kind}.with index is out of range.` : "Invalid typed array index")
          }
          return same(target, array.with(resolved, element as never))
        }
        if (bytes) return replace(optNumber(args[0]) ?? 0, args[1])
        return integers([args[0]], ([index]) =>
          withPrimitives("number", [args[1]], ([value]) => replace(index ?? 0, value)),
        )
      },
    ],
    [
      "copyWithin",
      2,
      (thisValue, args) => {
        const target = shared(thisValue, "copyWithin")
        const copy = (to: number | undefined, start: number | undefined, end: number | undefined) => {
          target.array.copyWithin(to ?? 0, start ?? 0, end)
          return target
        }
        if (bytes) return copy(optNumber(args[0]), optNumber(args[1]), optNumber(args[2]))
        return integers([args[0], args[1], args[2]], ([to, start, end]) => copy(to, start, end))
      },
    ],
    [
      "indexOf",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "indexOf")
        return target.array.indexOf(search(target.tag, args[0]) as never, optNumber(args[1]))
      },
    ],
    [
      "lastIndexOf",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "lastIndexOf")
        return args.length < 2
          ? target.array.lastIndexOf(search(target.tag, args[0]) as never)
          : target.array.lastIndexOf(search(target.tag, args[0]) as never, optNumber(args[1]))
      },
    ],
    [
      "includes",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "includes")
        return target.array.includes(search(target.tag, args[0]) as never, optNumber(args[1]))
      },
    ],
    [
      "join",
      1,
      (thisValue, args) => self(thisValue, "join").join(args[0] === undefined ? "," : coerceToString(args[0])),
    ],
    ["toString", 0, (thisValue) => self(thisValue, "toString").toString()],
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
  methods(builtins, ctor, [
    ["isView", 1, (_, args) => args[0] instanceof TypedArrayObj || args[0] instanceof DataViewObj],
  ])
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
