import { Invoke } from "../runtime/signals.js"
import { type Builtins, primitivePrototype } from "../runtime/intrinsics.js"
import { builtinCursor } from "../runtime/operations.js"
import { constructor, methods, prototypeFrom, receiver, iteratorMethods } from "../runtime/native.js"
import { checkArrayLength, checkStringLength, MAX_ARRAY_LENGTH } from "../runtime/limits.js"
import { invalidData, IteratorSymbol, rangeError, typeError } from "../runtime/model.js"
import {
  changed,
  define,
  get,
  has,
  hidden,
  remove,
  set,
  Arr,
  TypedArrayObj,
  DateObj,
  ErrorObj,
  GeneratorObj,
  Obj,
  PromiseObj,
  RegExpObj,
  URLObj,
  URLSearchParamsObj,
  coerceToInteger,
  coerceToNumber,
  coerceToString,
  rejectAddition,
  type NativeResult,
  type Value,
} from "../runtime/objects.js"
import { describeValue, rejectCircularInsertion, typeofValue } from "../runtime/references.js"
import { classTag } from "./object.js"
import { requireCallback, withPrimitives, readsPending, withReads } from "../runtime/callback.js"
import type { Interpreter } from "../runtime/interpreter.js"
import { compareText } from "../runtime/operations.js"

const arrayLikeSource = (source: Value): { readonly length: number; readonly source: Obj } => {
  // JS would treat a promise as an empty array-like; that would hide a missing `await`.
  if (source instanceof Obj && !(source instanceof PromiseObj)) {
    const length = Math.max(0, coerceToInteger(get(source, "length")))
    checkArrayLength(length)
    return { length, source }
  }
  throw invalidData(`Array.from expects an iterable or array-like value, received ${describeValue(source)}.`)
}

const iterable = (builtins: Builtins, value: Value) => {
  if (builtinCursor(builtins, value) !== undefined) return true
  if (!(value instanceof Obj)) return false
  const method = get(value, IteratorSymbol)
  return method !== undefined && method !== null
}

const arrayFrom = <R>(ctx: Interpreter<R>, args: Array<Value>) => withReads(() => arrayFromReads(ctx, args))

// Under `withReads`: an iterator method that is a getter is read before `length` could be.
const arrayFromReads = <R>(ctx: Interpreter<R>, args: Array<Value>): Value | Invoke => {
  const source = args[0]
  const mapper = args.length < 2 || args[1] === undefined ? undefined : requireCallback(args[1], "Array.from")
  if (iterable(ctx.builtins, source)) {
    return new Invoke(ctx.prelude.fn("arrayFromIterable"), undefined, [source, mapper, args[2]], undefined)
  }
  if (readsPending()) return undefined
  if (source instanceof GeneratorObj) {
    throw typeError(`Array.from expects a synchronous iterable or array-like value, received ${describeValue(source)}.`)
  }
  const arrayLike = arrayLikeSource(source)
  if (mapper === undefined) {
    return new Arr(
      ctx.builtins.Array,
      Array.from({ length: arrayLike.length }, (_, index) => get(arrayLike.source, index)),
    )
  }
  return new Invoke(
    ctx.prelude.fn("arrayFromLike"),
    undefined,
    [arrayLike.source, arrayLike.length, mapper, args[2]],
    undefined,
  )
}

/** Where a sort puts its result: back into an array or bytes, or into a new array. */
export type SortInto =
  | "Array.sort"
  | "Array.toSorted"
  | "Uint8Array.sort"
  | "Uint8Array.toSorted"
  | "TypedArray.sort"
  | "TypedArray.toSorted"

/** The most values the default sort sorts in one native call; more sort in bounded steps (see `sortDefault`). */
export const SORT_RUN = 4096

/**
 * Sorts `target`'s values: at once without a comparator, unless there are many, otherwise in the prelude
 * (`sortWith`), which calls it. The merges of a top-down merge sort are planned here, in post-order, so the prelude
 * compares in the same order as the recursive sort. Holes and undefined values sort last without being compared.
 */
export const sortArray = <R>(
  ctx: Interpreter<R>,
  target: Arr | TypedArrayObj,
  comparator: Value,
  into: SortInto,
): NativeResult => {
  const builtins = ctx.builtins
  const items = target instanceof Arr ? [...target.items] : [...target.array]
  // Counted before any comparator runs; a comparator that changes the array does not change where holes go.
  let holes = 0
  if (target instanceof Arr) for (let index = 0; index < items.length; index++) if (!(index in target.items)) holes++
  const callback = comparator === undefined ? undefined : requireCallback(comparator, into)
  if (callback === undefined) {
    // Plain objects and class instances have no order of their own: a default sort that would compare one asks for a
    // comparator instead. Built-ins with a text form (arrays, Dates, URLs, ...) sort by it, as in JavaScript.
    if (items.some(unsortable) && items.filter((item) => item !== undefined).length > 1) {
      const name = into.endsWith("toSorted") ? "toSorted" : "sort"
      throw typeError(
        `${name} without a comparator needs numbers or strings; pass a comparator for objects, e.g. (a, b) => a.age - b.age`,
      )
    }
    // Objects convert as String() would, in program code, so the conversion is interruptible and sees program methods.
    return withPrimitives(
      "string",
      items.filter((item) => item instanceof Obj),
      (texts) => {
        let at = 0
        const primitives = items.map((item) => (item instanceof Obj ? texts[at++] : item))
        return sortDefault(ctx, target, into, holes, items, primitives)
      },
      true,
    )
  }
  const defined = new Arr(
    builtins.Array,
    items.filter((item) => item !== undefined),
  )
  const undefs = items.length - defined.items.length
  const merges: Array<number> = []
  const plan = (low: number, high: number) => {
    if (high - low <= 1) return
    const middle = low + Math.floor((high - low) / 2)
    plan(low, middle)
    plan(middle, high)
    merges.push(low, middle, high)
  }
  plan(0, defined.items.length)
  const args = [target, into, holes, callback, defined, undefs, new Arr(builtins.Array, merges)]
  return new Invoke(ctx.prelude.fn("sortWith"), undefined, args, undefined)
}

const unsortable = (item: Value) =>
  item instanceof Obj &&
  !(item instanceof Arr) &&
  !(item instanceof DateObj) &&
  !(item instanceof RegExpObj) &&
  !(item instanceof URLObj) &&
  !(item instanceof URLSearchParamsObj) &&
  !(item instanceof TypedArrayObj) &&
  !(item instanceof ErrorObj)

// A default sort of `items` by `primitives`, their values with objects converted to strings: at once, unless there
// are many, otherwise in bounded steps in the prelude.
const sortDefault = <R>(
  ctx: Interpreter<R>,
  target: Arr | TypedArrayObj,
  into: SortInto,
  holes: number,
  items: Array<Value>,
  primitives: Array<Value>,
): Value | Invoke => {
  if (items.length <= SORT_RUN) {
    const keys = sortKeys(primitives)
    // Undefined entries stay undefined so sort still puts them last.
    const keyed = items.map((item, at) => (item === undefined ? undefined : ([keys[at], item] as const)))
    const compare = keyOrder(keys)
    keyed.sort((a, b) => compare(a![0], b![0]))
    return sorted(
      ctx.builtins,
      target,
      into,
      holes,
      keyed.map((entry) => entry?.[1]),
    )
  }
  const array = (values: Array<Value>) =>
    new Arr(
      ctx.builtins.Array,
      values.filter((_, at) => items[at] !== undefined),
    )
  const defined = array(items)
  const args = [target, into, holes, defined, items.length - defined.items.length, array(primitives)]
  return new Invoke(ctx.prelude.fn("sortDefault"), undefined, args, undefined)
}

/**
 * The keys a default sort compares (see `keyOrder`): when the values are all numbers and BigInts (undefined is
 * left aside, as the sort puts it last), the values themselves, compared by value; otherwise each value's string. A
 * deliberate difference from JavaScript, whose default sort compares numbers as text (`[10, 9, 1].sort()` is
 * `[1, 10, 9]` there). Equal BigInts, whose decimal text is slow, share one string.
 */
export const sortKeys = (items: Array<Value>): Array<Value> => {
  if (items.some(numeric) && items.every((item) => item === undefined || numeric(item))) return items
  const bigints = new Map<bigint, string>()
  return items.map((item) => {
    if (typeof item !== "bigint") return coerceToString(item)
    const known = bigints.get(item)
    if (known !== undefined) return known
    const text = coerceToString(item)
    bigints.set(item, text)
    return text
  })
}

const numeric = (item: Value) => typeof item === "number" || typeof item === "bigint"

/** How to compare keys from `sortKeys`: strings as text; numbers and BigInts by value, -0 equal to 0 and NaN last. */
export const keyOrder = (keys: Array<Value>): ((a: Value, b: Value) => number) =>
  typeof keys.find((key) => key !== undefined) === "string" ? (compareText as (a: Value, b: Value) => number) : compareNumeric

const compareNumeric = (a: Value, b: Value): number => {
  if (typeof a === "number" && Number.isNaN(a)) return typeof b === "number" && Number.isNaN(b) ? 0 : 1
  if (typeof b === "number" && Number.isNaN(b)) return -1
  return (a as number) < (b as number) ? -1 : (a as number) > (b as number) ? 1 : 0
}

export const sorted = (
  builtins: Builtins,
  target: Arr | TypedArrayObj,
  into: SortInto,
  holes: number,
  result: Array<Value>,
) => {
  if (target instanceof TypedArrayObj) {
    target.array.set(result as never)
    return target
  }
  if (into === "Array.toSorted") return new Arr(builtins.Array, result)
  changed(target)
  const items = target.items
  const count = result.length - holes
  result.slice(0, count).forEach((item, index) => {
    items[index] = item
  })
  Array.from({ length: holes }, (_, index) => count + index).forEach((index) => {
    delete items[index]
  })
  return target
}

// Array constructs identically with or without new, like JS.
export const arrayGlobal = <R>(ctx: Interpreter<R>) => {
  const builtins = ctx.builtins
  const proto = builtins.Array
  const wrap = (items: Array<Value>) => new Arr(proto, items)
  const construct = (args: Array<Value>, into: Obj): Arr => {
    if (args.length !== 1) return new Arr(into, [...args])
    const first = args[0]
    if (typeof first !== "number") return new Arr(into, [first])
    if (!Number.isInteger(first) || first < 0 || first > MAX_ARRAY_LENGTH) throw rangeError("Invalid array length.")
    // Sparse like JS: Array(3) has holes, and combinator loops already skip them.
    return new Arr(into, new Array(first))
  }
  const array = constructor(builtins, proto, {
    name: "Array",
    length: 1,
    call: (_, args) => construct(args, proto),
    construct: (args, newTarget) => construct(args, prototypeFrom(newTarget, proto)),
  })
  methods(builtins, array, [
    ["isArray", 1, (_, args) => args[0] instanceof Arr],
    ["of", 0, (_, args) => wrap([...args])],
    ["from", 1, (_, args) => arrayFrom(ctx, args)],
  ])

  const self = (thisValue: Value, name: string) => receiver(Arr, thisValue, `Array.prototype.${name}`)
  // A mutating method fails where its first element write, delete, or `length` write would on a frozen, sealed, or
  // non-extensible array. `growth` is given by the methods that always write `length`, even when it is 0; holes a
  // method would fill on a non-extensible array are not checked.
  const mutable = (target: Arr, growth?: number): Arr => {
    const length = target.items.length
    if ((growth ?? 0) > 0) rejectAddition(target, length)
    if ((growth ?? 0) < 0 && length > 0 && !target.elements.configurable) {
      throw typeError(`Cannot delete property '${length - 1}'.`)
    }
    if (!target.elements.writable && (length > 0 || growth !== undefined)) {
      throw typeError(`Cannot assign to read only property '${length > 0 ? 0 : "length"}'.`)
    }
    changed(target)
    return target
  }
  const optNumber = (value: Value): number | undefined => (value === undefined ? undefined : coerceToInteger(value))

  methods(builtins, proto, [
    [
      "join",
      1,
      (thisValue, args) => {
        // .map would keep holes, which the conversion would then hand to the body as undefined.
        const parts = Array.from(self(thisValue, "join").items, (item) => item ?? "")
        return withPrimitives("string", [args[0] === undefined ? "," : args[0], ...parts], ([separator, ...items]) =>
          joinText(items, coerceToString(separator)),
        )
      },
    ],
    [
      "toString",
      0,
      (thisValue) =>
        withReads(() => {
          const target = thisValue instanceof Obj ? thisValue : primitivePrototype(builtins, thisValue)
          if (target === undefined) throw typeError("Array.prototype.toString called on null or undefined.")
          const join = get(target, "join")
          if (readsPending()) return undefined
          if (typeofValue(join) !== "function") return `[object ${classTag(ctx, thisValue)}]`
          return new Invoke(requireCallback(join, "Array.prototype.toString"), thisValue, [], undefined)
        }),
    ],
    [
      "includes",
      1,
      (thisValue, args) => {
        return self(thisValue, "includes").items.includes(args[0], optNumber(args[1]))
      },
    ],
    ["indexOf", 1, (thisValue, args) => self(thisValue, "indexOf").items.indexOf(args[0], optNumber(args[1]))],
    [
      "lastIndexOf",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "lastIndexOf").items
        // An explicit undefined is a fromIndex of 0, unlike omitting it.
        return args.length < 2 ? target.lastIndexOf(args[0]) : target.lastIndexOf(args[0], optNumber(args[1]))
      },
    ],
    ["at", 1, (thisValue, args) => self(thisValue, "at").items.at(optNumber(args[0]) ?? 0)],
    [
      "slice",
      2,
      (thisValue, args) => wrap(self(thisValue, "slice").items.slice(optNumber(args[0]), optNumber(args[1]))),
    ],
    [
      "concat",
      1,
      (thisValue, args) => {
        const joined = self(thisValue, "concat").items.concat(
          ...args.map((item) => (item instanceof Arr ? item.items : item)),
        )
        checkArrayLength(joined.length)
        return wrap(joined)
      },
    ],
    [
      "flat",
      0,
      (thisValue, args) => {
        const flatten = (items: Array<Value>, depth: number): Array<Value> =>
          items.flatMap((item) => (item instanceof Arr && depth > 0 ? flatten(item.items, depth - 1) : [item]))
        const flattened = flatten(self(thisValue, "flat").items, optNumber(args[0]) ?? 1)
        checkArrayLength(flattened.length)
        return wrap(flattened)
      },
    ],
    [
      "reverse",
      0,
      (thisValue) => {
        const target = self(thisValue, "reverse")
        // Fewer than two elements means no writes at all, so a frozen one-element array reverses fine.
        if (target.items.length > 1) mutable(target)
        target.items.reverse()
        return target
      },
    ],
    ["sort", 1, (thisValue, args) => sortArray(ctx, mutable(self(thisValue, "sort")), args[0], "Array.sort")],
    ["toSorted", 1, (thisValue, args) => sortArray(ctx, self(thisValue, "toSorted"), args[0], "Array.toSorted")],
    ["toReversed", 0, (thisValue) => wrap([...self(thisValue, "toReversed").items].reverse())],
    [
      "with",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "with").items
        const index = optNumber(args[0]) ?? 0
        const resolved = index < 0 ? target.length + index : index
        if (resolved < 0 || resolved >= target.length) throw rangeError("Array.with index is out of range.")
        const copied = [...target]
        copied[resolved] = args[1]
        return wrap(copied)
      },
    ],
    [
      "push",
      1,
      (thisValue, args) => {
        const target = mutable(self(thisValue, "push"), args.length)
        // Validate all insertions before mutating to avoid partial cyclic updates.
        for (const item of args) rejectCircularInsertion(target, item, "Array.push result")
        return target.items.push(...args)
      },
    ],
    [
      "unshift",
      1,
      (thisValue, args) => {
        const target = mutable(self(thisValue, "unshift"), args.length)
        for (const item of args) rejectCircularInsertion(target, item, "Array.unshift result")
        return target.items.unshift(...args)
      },
    ],
    ["pop", 0, (thisValue) => mutable(self(thisValue, "pop"), -1).items.pop()],
    ["shift", 0, (thisValue) => mutable(self(thisValue, "shift"), -1).items.shift()],
    [
      "splice",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "splice")
        const length = target.items.length
        const start = optNumber(args[0]) ?? 0
        const from = start < 0 ? Math.max(length + start, 0) : Math.min(start, length)
        const deleteCount =
          args.length === 1 ? length - from : Math.min(Math.max(optNumber(args[1]) ?? 0, 0), length - from)
        const inserted = args.slice(2)
        for (const item of inserted) rejectCircularInsertion(target, item, "Array.splice result")
        mutable(target, inserted.length - deleteCount)
        return wrap(target.items.splice(from, deleteCount, ...inserted))
      },
    ],
    [
      "toSpliced",
      2,
      (thisValue, args) => {
        const copied = [...self(thisValue, "toSpliced").items]
        if (args.length === 0) return wrap(copied)
        const start = optNumber(args[0]) ?? 0
        if (args.length === 1) copied.splice(start)
        else copied.splice(start, optNumber(args[1]) ?? 0, ...args.slice(2))
        return wrap(copied)
      },
    ],
    [
      "fill",
      1,
      (thisValue, args) => {
        const target = mutable(self(thisValue, "fill"))
        rejectCircularInsertion(target, args[0], "Array.fill result")
        target.items.fill(args[0], optNumber(args[1]), optNumber(args[2]))
        return target
      },
    ],
    [
      "copyWithin",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "copyWithin")
        // `len` is read once, before `start`'s `valueOf` can shrink the array; the number rides through the
        // conversions unchanged, as Date setters carry their time.
        return withPrimitives("number", [target.items.length, args[0], args[1], args[2]], ([length, t, s, e]) => {
          mutable(target)
          const len = coerceToNumber(length)
          const relative = (value: Value, fallback: number) => {
            if (value === undefined) return fallback
            const at = coerceToInteger(value)
            return at < 0 ? Math.max(len + at, 0) : Math.min(at, len)
          }
          const to = relative(t, 0)
          const from = relative(s, 0)
          const final = e === undefined ? len : relative(e, len)
          if (from >= final) return target
          const count = Math.min(final - from, len - to)
          // An unchanged length and no holes in the source range copy in one native step; the per-index
          // HasProperty/Get/Set or delete loop runs only after a shrink or over holes.
          if (target.items.length === len) {
            let holes = false
            for (let at = from; at < from + count; at++) {
              if (!(at in target.items)) {
                holes = true
                break
              }
            }
            if (!holes) {
              target.items.copyWithin(to, from, final)
              return target
            }
          }
          let [source, destination, direction] =
            from < to && to < from + count ? [from + count - 1, to + count - 1, -1] : [from, to, 1]
          for (let remaining = count; remaining > 0; remaining--) {
            if (has(target, source)) set(target, destination, get(target, source))
            else if (!remove(target, destination)) throw typeError(`Cannot delete property '${destination}'.`)
            source += direction
            destination += direction
          }
          return target
        })
      },
    ],
    ...iteratorMethods(builtins, self),
    // The callback methods are the prelude's.
  ])
  define(proto, IteratorSymbol, get(proto, "values"), hidden)
  return array
}

// Converts and joins, refusing before any conversion when the result would be too long: a BigInt's decimal form takes
// tens of milliseconds near the size limit, so its length is estimated from its bits first.
const joinText = (items: Array<Value>, separator: string): string => {
  const estimate = items.reduce<number>(
    (total, item) =>
      total + separator.length + (typeof item === "bigint" ? decimalLength(item) : typeof item === "string" ? item.length : 0),
    0,
  )
  checkStringLength(estimate - separator.length)
  const joined = items.map(coerceToString).join(separator)
  checkStringLength(joined.length)
  return joined
}

/** At most how many characters a BigInt's decimal form has, sign included. */
const decimalLength = (value: bigint): number =>
  Math.floor((value < 0n ? -value : value).toString(16).length * 4 * Math.LOG10E * Math.LN2) + 2
