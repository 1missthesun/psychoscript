import { readsPending, requireCallback, withPrimitives, withReads } from "../runtime/callback.js"
import { createAbortError, createTimeoutError } from "../runtime/errors.js"
import type { Interpreter } from "../runtime/interpreter.js"
import { Throw, ToStringTagSymbol, typeError } from "../runtime/model.js"
import { constructor, methods, prototypeFrom, receiver, requiresNew } from "../runtime/native.js"
import {
  type AbortListener,
  AbortControllerObj,
  AbortSignalObj,
  Arr,
  type Callable,
  coerceToString,
  define,
  defineAccessor,
  get,
  Obj,
  readonly,
  type Value,
} from "../runtime/objects.js"
import { typeofValue } from "../runtime/references.js"
import { Invoke } from "../runtime/signals.js"

const illegalConstructor = (name: string) => (): never => {
  throw typeError(`Illegal constructor: ${name} cannot be constructed directly.`)
}

const isExpired = <R>(ctx: Interpreter<R>, signal: AbortSignalObj): boolean =>
  !signal.aborted &&
  signal.timeoutAt !== undefined &&
  ctx.vm.turn >= signal.readyTurn &&
  ctx.vm.timerNow >= signal.timeoutAt

const removeListenerById = (signal: AbortSignalObj, id: number): void => {
  const index = signal.listeners.findIndex((entry) => entry.id === id)
  if (index < 0) return
  const entry = signal.listeners[index]!
  entry.removed = true
  signal.listeners.splice(index, 1)
  if (entry.onabort) signal.onabort = null
}

/**
 * Transitions `signal` and all non-aborted transitive `AbortSignal.any` dependents to aborted with `reason` before any
 * listener runs (matching the DOM `signal abort` algorithm), removes listeners tied via `options.signal`, detaches
 * timers, and propagates the abort to any linked host `AbortSignal`s. Returns the newly aborted signals in dispatch
 * order (empty when `signal` was already aborted).
 */
export const abortSignal = <R>(ctx: Interpreter<R>, signal: AbortSignalObj, reason?: Value): Array<AbortSignalObj> => {
  if (signal.aborted) return []
  const resolved = reason === undefined ? createAbortError(ctx) : reason
  const aborted: Array<AbortSignalObj> = []
  const queue: Array<AbortSignalObj> = [signal]
  for (let i = 0; i < queue.length; i++) {
    const current = queue[i]!
    if (current.aborted) continue
    current.aborted = true
    current.reason = resolved
    current.timeoutAt = undefined
    current.readyTurn = 0
    if (current.watched) {
      current.watched = false
      ctx.vm.unwatchSignal(current)
    }
    aborted.push(current)
    if (current.dependents.length > 0) {
      for (const dependent of current.dependents) {
        if (!dependent.aborted) queue.push(dependent)
      }
      current.dependents = []
    }
    current.sources = []
  }
  for (const current of aborted) {
    if (current.removals.length > 0) {
      for (const removal of current.removals) removeListenerById(removal.signal, removal.id)
      current.removals = []
    }
  }
  for (const current of aborted) ctx.hosts?.abortSignal?.(current)
  return aborted
}

/**
 * Lazily aborts `signal` (or the earliest expired transitive `AbortSignal.any` source) if its timeout deadline has
 * passed on or before the VM's current macrotask turn. Queues a dispatch job if any newly aborted signal has listeners.
 */
export const checkSignalExpired = <R>(ctx: Interpreter<R>, signal: AbortSignalObj): boolean => {
  if (signal.aborted) return true
  let earliest: AbortSignalObj | undefined
  const seen = new Set<AbortSignalObj>()
  const stack: Array<AbortSignalObj> = [signal]
  while (stack.length > 0) {
    const current = stack.pop()!
    if (seen.has(current)) continue
    seen.add(current)
    if (current.aborted) {
      // A source aborted lazily shouldn't leave a dependent behind, as `abortSignal` walks dependents, so skip.
      continue
    }
    if (isExpired(ctx, current) && (earliest === undefined || current.timeoutAt! < earliest.timeoutAt!)) {
      earliest = current
    }
    for (const source of current.sources) stack.push(source)
  }
  if (earliest === undefined) return false
  const aborted = abortSignal(ctx, earliest, createTimeoutError(ctx))
  if (aborted.some((item) => item.listeners.length > 0)) {
    ctx.vm.scheduler.enqueue(
      earliest.cellTag === undefined
        ? { kind: "abort", signals: aborted }
        : { kind: "abort", signals: aborted, tag: earliest.cellTag },
    )
  }
  return signal.aborted
}

/** Registers `signal` and any non-aborted transitive timeout sources with the VM's active timer list. */
export const watchSignalTree = <R>(ctx: Interpreter<R>, signal: AbortSignalObj): void => {
  const seen = new Set<AbortSignalObj>()
  const stack: Array<AbortSignalObj> = [signal]
  while (stack.length > 0) {
    const current = stack.pop()!
    if (current.aborted || seen.has(current)) continue
    seen.add(current)
    if (current.timeoutAt !== undefined) ctx.vm.watchSignal(current)
    for (const source of current.sources) stack.push(source)
  }
}

/** Whether `signal` or any non-aborted transitive dependent currently has an active abort listener or `onabort`. */
export const hasVmListener = <R>(ctx: Interpreter<R>, signal: AbortSignalObj): boolean => {
  const seen = new Set<AbortSignalObj>()
  const stack: Array<AbortSignalObj> = [signal]
  while (stack.length > 0) {
    const current = stack.pop()!
    if (current.aborted || seen.has(current)) continue
    seen.add(current)
    for (const entry of [...current.listeners]) {
      if (entry.removed) continue
      if (entry.signal !== undefined && checkSignalExpired(ctx, entry.signal)) {
        removeListenerById(current, entry.id)
        continue
      }
      return true
    }
    for (const dependent of current.dependents) stack.push(dependent)
  }
  return false
}

/** Snapshot of listener IDs registered on `signal` when an abort event starts dispatching. */
export const abortListenerIds = <R>(ctx: Interpreter<R>, signal: AbortSignalObj): Arr =>
  new Arr(
    ctx.builtins.Array,
    signal.listeners.filter((entry) => !entry.removed).map((entry) => entry.id),
  )

/** Resolves a snapshotted listener ID for dispatch, removing `once` entries and skipping removed/aborted ones. */
export const takeAbortListener = <R>(ctx: Interpreter<R>, signal: AbortSignalObj, id: number): Value => {
  const index = signal.listeners.findIndex((entry) => entry.id === id)
  if (index < 0) return undefined
  const entry = signal.listeners[index]!
  if (entry.removed) return undefined
  if (entry.signal !== undefined && checkSignalExpired(ctx, entry.signal)) {
    removeListenerById(signal, entry.id)
    return undefined
  }
  const listener = entry.listener
  if (entry.once) {
    entry.removed = true
    signal.listeners.splice(index, 1)
  }
  return listener
}

/** Builds a composite `AbortSignal` from an already-collected array of input values. */
export const abortSignalAny = <R>(ctx: Interpreter<R>, items: ReadonlyArray<Value>): AbortSignalObj => {
  const signals: Array<AbortSignalObj> = []
  for (const item of items) {
    if (!(item instanceof AbortSignalObj)) {
      throw typeError("AbortSignal.any expects an iterable of AbortSignal values.")
    }
    signals.push(item)
  }
  const composite = new AbortSignalObj(ctx.builtins.AbortSignal)
  for (const source of signals) {
    if (checkSignalExpired(ctx, source)) {
      composite.aborted = true
      composite.reason = source.reason
      return composite
    }
  }
  const unique = new Set<AbortSignalObj>()
  for (const source of signals) {
    if (unique.has(source)) continue
    unique.add(source)
    composite.sources.push(source)
    source.dependents.push(composite)
  }
  return composite
}

const setOnAbort = <R>(ctx: Interpreter<R>, signal: AbortSignalObj, value: Value): void => {
  const existing = signal.listeners.find((entry) => entry.onabort && !entry.removed)
  if (typeofValue(value) !== "function") {
    signal.onabort = null
    if (existing !== undefined) removeListenerById(signal, existing.id)
    return
  }
  const callback: Callable = requireCallback(value, "AbortSignal.onabort")
  signal.onabort = callback
  if (existing !== undefined) {
    existing.listener = callback
    return
  }
  const alreadyAborted = checkSignalExpired(ctx, signal)
  const entry: AbortListener = {
    id: signal.nextListenerId++,
    listener: callback,
    once: false,
    capture: false,
    onabort: true,
    removed: false,
  }
  signal.listeners.push(entry)
  if (!alreadyAborted) watchSignalTree(ctx, signal)
}

export const abortSignalGlobal = <R>(ctx: Interpreter<R>) => {
  const builtins = ctx.builtins
  const proto = builtins.AbortSignal
  const ctor = constructor(builtins, proto, {
    name: "AbortSignal",
    length: 0,
    call: illegalConstructor("AbortSignal"),
    construct: illegalConstructor("AbortSignal"),
  })
  const self = (thisValue: Value, name: string) => receiver(AbortSignalObj, thisValue, name)
  defineAccessor(proto, "aborted", (thisValue) => checkSignalExpired(ctx, self(thisValue, "get AbortSignal.prototype.aborted")))
  defineAccessor(proto, "reason", (thisValue) => {
    const target = self(thisValue, "get AbortSignal.prototype.reason")
    checkSignalExpired(ctx, target)
    return target.reason
  })
  defineAccessor(
    proto,
    "onabort",
    (thisValue) => self(thisValue, "get AbortSignal.prototype.onabort").onabort,
    (thisValue, value) => setOnAbort(ctx, self(thisValue, "set AbortSignal.prototype.onabort"), value),
  )
  methods(builtins, proto, [
    [
      "throwIfAborted",
      0,
      (thisValue) => {
        const target = self(thisValue, "AbortSignal.prototype.throwIfAborted")
        if (checkSignalExpired(ctx, target)) throw new Throw(target.reason)
        return undefined
      },
    ],
    [
      "addEventListener",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "AbortSignal.prototype.addEventListener")
        if (args.length < 2) throw typeError("AbortSignal.prototype.addEventListener requires 2 arguments.")
        return withPrimitives(
          "string",
          [args[0]],
          ([rawType]) =>
            withReads(() => {
              const type = coerceToString(rawType)
              const listener = args[1]
              const options = args[2]
              let capture = false
              let once = false
              let optSignal: AbortSignalObj | undefined
              if (typeof options === "boolean") {
                capture = options
              } else if (options instanceof Obj) {
                capture = Boolean(get(options, "capture"))
                once = Boolean(get(options, "once"))
                const rawSignal = get(options, "signal")
                if (rawSignal !== undefined) {
                  if (!(rawSignal instanceof AbortSignalObj)) {
                    throw typeError("addEventListener's signal option must be an AbortSignal.")
                  }
                  optSignal = rawSignal
                }
              } else if (options !== undefined && options !== null) {
                capture = Boolean(options)
              }
              if (readsPending()) return undefined
              if (listener === null || listener === undefined) return undefined
              if (typeofValue(listener) === "function") {
                requireCallback(listener, "AbortSignal.addEventListener")
              } else if (!(listener instanceof Obj)) {
                throw typeError(
                  "AbortSignal.prototype.addEventListener expects a function or an object with a handleEvent method.",
                )
              }
              if (type !== "abort") return undefined
              if (optSignal !== undefined && checkSignalExpired(ctx, optSignal)) return undefined
              if (
                target.listeners.some(
                  (entry) => !entry.onabort && !entry.removed && entry.listener === listener && entry.capture === capture,
                )
              ) {
                return undefined
              }
              const alreadyAborted = checkSignalExpired(ctx, target)
              const entry: AbortListener = {
                id: target.nextListenerId++,
                listener: listener as Callable | Obj,
                once,
                capture,
                onabort: false,
                removed: false,
                ...(optSignal === undefined ? {} : { signal: optSignal }),
              }
              target.listeners.push(entry)
              if (optSignal !== undefined) optSignal.removals.push({ signal: target, id: entry.id })
              if (!alreadyAborted) watchSignalTree(ctx, target)
              return undefined
            }),
          true,
        )
      },
    ],
    [
      "removeEventListener",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "AbortSignal.prototype.removeEventListener")
        if (args.length < 2) throw typeError("AbortSignal.prototype.removeEventListener requires 2 arguments.")
        return withPrimitives(
          "string",
          [args[0]],
          ([rawType]) =>
            withReads(() => {
              const type = coerceToString(rawType)
              const listener = args[1]
              const options = args[2]
              const capture =
                options instanceof Obj ? Boolean(get(options, "capture")) : options !== undefined && options !== null && Boolean(options)
              if (readsPending()) return undefined
              if (listener === null || listener === undefined) return undefined
              if (typeofValue(listener) !== "function" && !(listener instanceof Obj)) {
                throw typeError(
                  "AbortSignal.prototype.removeEventListener expects a function or an object with a handleEvent method.",
                )
              }
              if (type !== "abort") return undefined
              const entry = target.listeners.find(
                (item) => !item.onabort && !item.removed && item.listener === listener && item.capture === capture,
              )
              if (entry !== undefined) removeListenerById(target, entry.id)
              return undefined
            }),
          true,
        )
      },
    ],
  ])
  define(proto, ToStringTagSymbol, "AbortSignal", readonly)
  methods(builtins, ctor, [
    [
      "abort",
      0,
      (_, args) => {
        const signal = new AbortSignalObj(proto)
        signal.aborted = true
        signal.reason = args[0] === undefined ? createAbortError(ctx) : args[0]
        return signal
      },
    ],
    [
      "timeout",
      1,
      (_, args) => {
        if (args.length === 0) throw typeError("AbortSignal.timeout requires 1 argument.")
        return withPrimitives(
          "number",
          [args[0]],
          ([raw]) => {
            const value = typeof raw === "number" ? raw : Number(raw)
            if (!Number.isFinite(value)) {
              throw typeError(
                `AbortSignal.timeout delay ${String(value)} is outside the range [0, ${Number.MAX_SAFE_INTEGER}].`,
              )
            }
            const delay = Math.trunc(value)
            if (delay < 0 || delay > Number.MAX_SAFE_INTEGER) {
              throw typeError(
                `AbortSignal.timeout delay ${String(value)} is outside the range [0, ${Number.MAX_SAFE_INTEGER}].`,
              )
            }
            if (typeof setTimeout !== "function") {
              throw typeError("AbortSignal.timeout is not available in this environment.")
            }
            const signal = new AbortSignalObj(proto)
            signal.timeoutAt = Date.now() + delay
            signal.readyTurn = ctx.vm.turn + 1
            signal.cellTag = ctx.vm.activeTag
            return signal
          },
          true,
        )
      },
    ],
    [
      "any",
      1,
      (_, args) => {
        if (args.length === 0) throw typeError("AbortSignal.any requires 1 argument.")
        return new Invoke(ctx.prelude.fn("abortSignalAny"), undefined, [args[0]], undefined)
      },
    ],
  ])
  return ctor
}

export const abortControllerGlobal = <R>(ctx: Interpreter<R>) => {
  const builtins = ctx.builtins
  const proto = builtins.AbortController
  const ctor = constructor(builtins, proto, {
    name: "AbortController",
    length: 0,
    call: requiresNew("AbortController"),
    construct: (_, newTarget) =>
      new AbortControllerObj(prototypeFrom(newTarget, proto), new AbortSignalObj(builtins.AbortSignal)),
  })
  const self = (thisValue: Value, name: string) => receiver(AbortControllerObj, thisValue, name)
  defineAccessor(proto, "signal", (thisValue) => self(thisValue, "get AbortController.prototype.signal").signal)
  methods(builtins, proto, [
    [
      "abort",
      0,
      (thisValue, args) => {
        const controller = self(thisValue, "AbortController.prototype.abort")
        const aborted = abortSignal(ctx, controller.signal, args[0])
        if (aborted.length === 0 || !aborted.some((signal) => signal.listeners.length > 0)) return undefined
        return new Invoke(ctx.prelude.fn("dispatchAbort"), undefined, [new Arr(builtins.Array, aborted)], undefined)
      },
    ],
  ])
  define(proto, ToStringTagSymbol, "AbortController", readonly)
  return ctor
}