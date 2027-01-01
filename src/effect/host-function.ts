export * as Host from "./host-function.js"

import { Cause, Effect, Exit } from "effect"
import type { Json } from "../data.js"
import {
  type Call,
  type CallResult,
  DurableFn,
  type DurableCall,
  Fn,
  Getter,
  HostDefect,
  HostWork,
  Interrupted,
  Namespace,
  type ObservedCall,
  promiseWork,
  type Snapshot,
  type Type,
} from "../runtime/contract.js"
import { HostFailure } from "../runtime/model.js"
import type { Services } from "./runtime.js"
import { adapt, work } from "./work.js"

// Host functions a program calls as globals. Arguments cross into the host as copies (`Date`, `Map`, `Set`,
// `Uint8Array`, `URL`, `Headers`, errors, plain data), and results cross back the same way; a function inside a
// result is callable too. A host function may return a value, a Promise, or an Effect, and an Effect's requirements
// join the runtime's environment. An Effect runs as `HostWork` with the services the run was started with.

export type { Call, CallResult, DurableCall, ObservedCall, Snapshot, Type }
export { DurableFn, Fn, Getter, Namespace }
export { functionMarker } from "../runtime/contract.js"

export type Properties = Readonly<Record<string, unknown>>

export type Options<P extends Properties = Properties> =
  | {
      readonly type?: "sync" | "sync-thenable"
      readonly idempotent?: false
      readonly snapshot?: Snapshot | undefined
      /**
       * The function whose `name` and `length` the program sees. By default the one given to `fn`, so a wrapper can
       * keep the name and length of the function it stands for.
       */
      readonly source?: Function
      /**
       * Lets a program call the function with `new`, as it would a class. `new` calls it the same way a plain call
       * does, and the program gets what it returns.
       */
      readonly constructible?: boolean
      /**
       * Lets the program pass back a function that was inside a result, on its own or inside an argument: it arrives
       * as the host function itself, and the run can't be suspended until the call completes. Without it, such a
       * function is treated like any other function in an argument (see `Runtime.Translate`).
       */
      readonly takesFunctions?: boolean
      /**
       * Own properties attached to the function in the program (methods, nested objects, constants), so one global or
       * returned value can be both callable and carry members (`agent(prompt)` and `agent.start(options)`).
       */
      readonly properties?: P | undefined
    }
  | {
      readonly type: "async"
      /**
       * Safe to run twice: a suspend interrupts a call in progress, and the resumed run calls it again with the same
       * key. Without it, a suspend fails while a call is in progress. A predicate decides per call, from the arguments
       * as they crossed to the host; it is called once, when the call is queued, and the saved call keeps its answer.
       * It must be synchronous, fast and pure, and must not mutate the arguments: they are the call's own.
       */
      readonly idempotent?: boolean | ((args: ReadonlyArray<unknown>) => boolean)
      readonly snapshot?: Snapshot | undefined
      readonly constructible?: boolean
      readonly takesFunctions?: boolean
      readonly source?: Function
      readonly properties?: P | undefined
    }

export { HostFailure as Failure }

type Requirements<A> = 0 extends 1 & A ? never : A extends Effect.Effect<infer _A, infer _E, infer R> ? R : never

// The function a `fn` was given, before `adapt` wrapped what it returns: `observe` builds its one Effect from it.
const raw = new WeakMap<Fn<any>, (args: ReadonlyArray<unknown>, call: Call) => unknown>()

type RawDurable = {
  readonly start: (args: ReadonlyArray<unknown>, call: Call) => unknown
  readonly wait: (data: unknown, call: DurableCall) => unknown
  readonly cancel: (data: unknown, call: DurableCall) => unknown
}

// A durable function's parts before `work` wrapped what they return, so `observe` runs each as one Effect. A
// hand-built `DurableFn` has none and is settled from its own parts instead.
const rawDurable = new WeakMap<DurableFn<any>, RawDurable>()

/** A host function: `f` gets the program's arguments, as they crossed, and the call. */
export const fn = <
  F extends (args: ReadonlyArray<any>, call: Call) => unknown,
  const P extends Properties = {},
>(
  f: F,
  options: Options<P> = {} as Options<P>,
): Fn<Requirements<ReturnType<F>> | Services<P>> => {
  const made = new Fn(
    (args, call) => {
      return adapt(f(args, call))
    },
    options.type ?? "sync",
    options.type === "async"
      ? typeof options.idempotent === "function"
        ? options.idempotent
        : options.idempotent === true
      : false,
    options.snapshot,
    options.constructible === true,
    options.takesFunctions === true,
    options.source ?? f,
    options.properties,
  )
  raw.set(made, f)
  return made
}

export type GetterOptions = {
  /** Whether the property is enumerable on the object. Defaults to `true`. */
  readonly enumerable?: boolean
  readonly snapshot?: Snapshot | undefined
}

/**
 * A lazy property getter backed by a synchronous host function: `f` is called only when the program reads the
 * property, and may return a value, a Promise, or an Effect (which suspends the read until it settles).
 */
export const getter = <F extends (call: Call) => unknown>(
  f: F,
  options: GetterOptions = {},
): Getter<Requirements<ReturnType<F>>> => {
  const run = (_args: ReadonlyArray<unknown>, call: Call) => {
    const result = f(call)
    return result instanceof Promise ? promiseWork(result) : result
  }
  const made = new Fn<Requirements<ReturnType<F>>>(
    (args, call) => adapt(run(args, call)),
    "sync",
    false,
    options.snapshot,
    false,
    false,
    f,
  )
  raw.set(made, run)
  return new Getter(made, options.enumerable ?? true)
}

/** A hook that runs before a call: `R` is the services it needs. */
type Before<R> = (call: ObservedCall) => Effect.Effect<void, unknown, R>

/** A hook that runs once a call has ended: `R` is the services it needs. */
type After<R> = (call: ObservedCall, result: CallResult) => Effect.Effect<void, never, R>

/**
 * Hooks around every call of an observed host function. A failing `before` stops the call. The two hooks may need
 * different services; `ObserveHooks<Audit>` gives both the same one.
 */
export type ObserveHooks<R1 = never, R2 = R1> = {
  readonly before?: Before<R1> | undefined
  readonly after?: After<R2> | undefined
}

/**
 * An observed host function: the services its hooks need join the ones it already had. A union is observed as a union
 * of what each kind observes. A plain JS function is lowered to a `Fn` first (see `observe`).
 */
export type Observed<T, R = never> =
  T extends Fn<infer R1>
    ? Fn<R1 | R>
    : T extends DurableFn<infer R1>
      ? DurableFn<R1 | R>
      : T extends Getter<infer R1>
        ? Getter<R1 | R>
        : T extends Namespace<infer R1>
          ? Namespace<R1 | R>
          : T extends (...args: any) => any
            ? Fn<R>
            : never

/** What `observe` accepts: a host function, a durable function, a getter, a namespace, or a plain JS function. */
export type Observable = Fn<any> | DurableFn<any> | Getter<any> | Namespace<any> | ((...args: Array<any>) => unknown)

/**
 * Wraps a host function so `before` runs before each call and `after` sees how it ended, once. Observe-only: the
 * arguments, the result and every option stay the function's own. `Host.observe(fn, {})` is `fn` itself.
 *
 * A durable function's `before` runs once, before `start`, and never on a resume; `after` runs when `wait` ends, or
 * when `cancel` ends a call `wait` did not report. A namespace's calls carry their resolved path, and function
 * members of properties are observed too, each key appended to the path. A plain JS function is lowered as a plain
 * host global is: `sync`, taking functions, with its own name and length.
 */
export const observe = <T extends Observable, R1 = never, R2 = never>(
  value: T,
  hooks: ObserveHooks<R1, R2>,
): Observed<T, R1 | R2> => {
  if (hooks.before === undefined && hooks.after === undefined) return value as unknown as Observed<T, R1 | R2>
  return observeValue(value, hooks, [], new Set()) as Observed<T, R1 | R2>
}

const observeValue = <R1, R2>(
  value: unknown,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): unknown => {
  if (value instanceof Fn) return observeFn(value, hooks, path, seen)
  if (value instanceof DurableFn) return observeDurable(value, hooks, path, seen)
  if (value instanceof Getter) return observeGetter(value, hooks, path, seen)
  if (value instanceof Namespace) return observeNamespace(value, hooks, path, seen)
  if (typeof value === "function") return observeFn(lower(value), hooks, path, seen)
  return value
}

const observeGetter = <R1, R2>(
  getter: Getter<any>,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Getter<R1 | R2> => new Getter(observeFn(getter.fn, hooks, path, seen), getter.enumerable)

const observeFn = <R1, R2>(
  fn: Fn<any>,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Fn<R1 | R2> => {
  const rawFn = raw.get(fn) ?? ((args: ReadonlyArray<unknown>, call: Call) => fn.run(args, call))
  return new Fn(
    (args, call) => adapt(observedRun(fn.type, observedCall(call, args, path), call, rawFn, hooks)),
    fn.type,
    fn.idempotent,
    fn.snapshot,
    fn.constructible,
    fn.takesFunctions,
    fn.source ?? fn.run,
    observeProperties(fn.properties, hooks, path, seen),
  ) as Fn<R1 | R2>
}

const observeDurable = <R1, R2>(
  fn: DurableFn<any>,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): DurableFn<R1 | R2> => {
  const parts: RawDurable = rawDurable.get(fn) ?? { start: fn.start, wait: fn.wait, cancel: fn.cancel }
  return new DurableFn<R1 | R2>(
    (args, call) => adapt(startRun(args, call, parts.start, hooks, path)),
    (data, call) => adapt(waitRun(data, call as DurableCall, parts.wait, hooks, path)),
    (data, call) => adapt(cancelRun(data, call as DurableCall, parts.cancel, hooks, path)),
    observeProperties(fn.properties, hooks, path, seen),
  )
}

const observeNamespace = <R1, R2>(
  ns: Namespace<any>,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Namespace<R1 | R2> =>
  new Namespace<R1 | R2>(
    (at, runId) => ns.keys(at, runId),
    (at, runId) => {
      const found = ns.resolve(at, runId)
      if (found instanceof HostFailure) return found
      return observeValue(found, hooks, [...path, ...at], seen) as Fn<R1 | R2> | DurableFn<R1 | R2>
    },
  )

// Observes the function-valued members of a properties object, keeping every key in its order. A value with nothing
// to observe is kept as it is.
const observeProperties = <R1, R2>(
  properties: Readonly<Record<string, unknown>> | undefined,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Readonly<Record<string, unknown>> | undefined =>
  properties === undefined ? undefined : (observeMembers(properties, hooks, path, seen) as Readonly<Record<string, unknown>>)

const observeMembers = <R1, R2>(
  members: object,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): object => {
  if (seen.has(members)) return members
  seen.add(members)
  let changed = false
  const out: Record<string, unknown> = {}
  for (const [key, member] of Object.entries(members)) {
    const next = observeMember(member, hooks, [...path, key], seen)
    if (next !== member) changed = true
    out[key] = next
  }
  seen.delete(members)
  return changed ? out : members
}

const observeMember = <R1, R2>(
  value: unknown,
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): unknown => {
  if (
    value instanceof Fn ||
    value instanceof DurableFn ||
    value instanceof Getter ||
    value instanceof Namespace ||
    typeof value === "function"
  ) {
    return observeValue(value, hooks, path, seen)
  }
  if (isPlainObject(value)) return observeMembers(value, hooks, path, seen)
  return value
}

const isPlainObject = (value: unknown): value is object => {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false
  const prototype = Object.getPrototypeOf(value)
  return prototype === Object.prototype || prototype === null
}

// A plain JS function as psychoscript lowers a plain function global (see `runtime/extensions.ts`): `sync`, taking
// functions, with its own name and length, and its own enumerable properties.
const lower = (value: Function): Fn<any> => {
  const entries = Object.entries(value)
  return fn(
    (args) => value(...args),
    {
      takesFunctions: true,
      source: value,
      ...(entries.length > 0 ? { properties: Object.fromEntries(entries) } : {}),
    },
  )
}

const observedCall = (call: Call, args: ReadonlyArray<unknown>, path: ReadonlyArray<string>): ObservedCall => ({
  key: call.key,
  args,
  path,
  suspending: call.suspending,
  get signal() {
    return call.signal
  },
  context: call.context,
})

// The object a durable call's `before` saw in `start`, kept on the driver by call id so a rebuilt wrapper (a round
// trip, a namespace lookup) still gives `after` the same one. A run resumed into a fresh runtime has no `start`, so
// `wait` or `cancel` builds a fresh object there: identity cannot hold across a resume.
const durableObserved = (call: DurableCall, path: ReadonlyArray<string>): ObservedCall => {
  const seen = call.observed?.get()
  if (seen !== undefined) return seen
  const observed = observedCall(call, call.args, path)
  call.observed?.set(observed)
  return observed
}

// A durable `start` as one Effect: `before` once, then the raw start. A failing start reports `after(failure)`; a
// failing `before` ends the call without one, and without starting anything.
const startRun = <R1, R2>(
  args: ReadonlyArray<unknown>,
  call: Call,
  run: RawDurable["start"],
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
): Effect.Effect<unknown, unknown, R1 | R2> =>
  Effect.gen(function* () {
    const observed = observedCall(call, args, path)
    call.observed?.set(observed)
    // A stop while `before` is pending unwinds this generator before `run`, so the phase never began and `after`
    // never runs, as a failing `before` already did.
    if (hooks.before !== undefined) yield* hooks.before(observed)
    let value: unknown
    try {
      value = run(args, call)
    } catch (error) {
      // A suspend detaches a pending start: no `after`, as `wait` already does.
      if (!call.suspending()) yield* Effect.uninterruptible(ended(observed, call, hooks.after, { status: "failure", error }))
      return yield* Effect.fail(error)
    }
    return yield* Effect.onExit(settleAll(value), (exit) =>
      // A success ends the call in `wait`, which reports it; a suspend detaches the start, so it reports nothing.
      Exit.isSuccess(exit) || call.suspending()
        ? Effect.void
        : Effect.uninterruptible(ended(observed, call, hooks.after, outcome(exit))),
    )
  })

// A durable `wait` as one Effect: its end is the call's end, unless the run is suspending, which detaches it.
const waitRun = <R1, R2>(
  data: unknown,
  call: DurableCall,
  run: RawDurable["wait"],
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
): Effect.Effect<unknown, unknown, R1 | R2> =>
  Effect.gen(function* () {
    const observed = durableObserved(call, path)
    let value: unknown
    try {
      value = run(data, call)
    } catch (error) {
      yield* Effect.uninterruptible(waitReported(observed, call, hooks.after, { status: "failure", error }))
      return yield* Effect.fail(error)
    }
    return yield* Effect.onExit(settleAll(value), (exit) => waitReported(observed, call, hooks.after, outcome(exit)))
  })

// `after` for a `wait`'s end, once: the flag lives on the driver's call, so a rebuilt wrapper still knows.
const waitReported = <R2>(
  observed: ObservedCall,
  call: DurableCall,
  after: After<R2> | undefined,
  result: CallResult,
): Effect.Effect<void, never, R2> => {
  // Only an `after` needs to know `wait` reported, so a call without one records nothing.
  if (call.suspending() || after === undefined) return Effect.void
  call.reported.set()
  return after(observed, result)
}

// A durable `cancel` as one Effect: it always runs on a real abort, and reports `interrupted` only for a call
// `wait` did not report.
const cancelRun = <R1, R2>(
  data: unknown,
  call: DurableCall,
  run: RawDurable["cancel"],
  hooks: ObserveHooks<R1, R2>,
  path: ReadonlyArray<string>,
): Effect.Effect<unknown, unknown, R1 | R2> =>
  Effect.gen(function* () {
    const observed = durableObserved(call, path)
    let value: unknown
    try {
      value = run(data, call)
    } catch (error) {
      yield* Effect.uninterruptible(cancelReported(observed, call, hooks.after))
      return yield* Effect.fail(error)
    }
    yield* Effect.onExit(settleAll(value), () => Effect.uninterruptible(cancelReported(observed, call, hooks.after)))
  })

const cancelReported = <R2>(
  observed: ObservedCall,
  call: DurableCall,
  after: After<R2> | undefined,
): Effect.Effect<void, never, R2> => {
  if (after === undefined || call.reported.get()) return Effect.void
  call.reported.set()
  return after(observed, { status: "interrupted" })
}

// One call as one Effect: `before`, the function, and `after` when it really ends.
const observedRun = <R1, R2>(
  type: Type,
  observed: ObservedCall,
  call: Call,
  raw: (args: ReadonlyArray<unknown>, call: Call) => unknown,
  hooks: ObserveHooks<R1, R2>,
): Effect.Effect<unknown, unknown, R1 | R2> =>
  Effect.gen(function* () {
    if (hooks.before !== undefined) yield* hooks.before(observed)
    let result: unknown
    try {
      result = raw(observed.args, call)
    } catch (error) {
      // Every other `after` runs as a finalizer, which is uninterruptible; this one must be too, so a stop can't
      // swallow the hook or replace the throw with an interruption.
      yield* Effect.uninterruptible(ended(observed, call, hooks.after, { status: "failure", error }))
      return yield* Effect.fail(error)
    }
    // A sync call that gave a Promise is still pending: the program gets a promise at once, and `after` waits for it.
    if (type !== "async" && result instanceof Promise) return pending(result, observed, call, hooks.after)
    if (type === "async")
      return yield* Effect.onExit(settleAll(result), (exit) => ended(observed, call, hooks.after, outcome(exit)))
    return yield* finishOnce(result, observed, call, hooks.after)
  })

// A sync call settles one layer. If that gives another Effect, Promise or HostWork, the program gets a promise for it
// and `after` waits for the end; otherwise `after` sees the value now.
const finishOnce = <R2>(
  value: unknown,
  observed: ObservedCall,
  call: Call,
  after: After<R2> | undefined,
): Effect.Effect<unknown, unknown, R2> =>
  Effect.flatMap(
    Effect.onExit(settleOnce(value), (exit) =>
      Exit.isSuccess(exit) && isPending(exit.value) ? Effect.void : ended(observed, call, after, outcome(exit)),
    ),
    (next) => Effect.succeed(isPending(next) ? pending(next, observed, call, after) : next),
  )

// What a sync call leaves pending the program's promise: an Effect that waits for the end and fires `after` there.
const pending = <R2>(
  value: unknown,
  observed: ObservedCall,
  call: Call,
  after: After<R2> | undefined,
): HostWork => {
  // The driver starts this work a step later, and a Promise that rejects in between would be unhandled: this marks it
  // observed without changing what `settleAll` sees.
  if (value instanceof Promise) value.catch(() => {})
  return work(Effect.onExit(settleAll(value), (exit) => ended(observed, call, after, outcome(exit))))
}

const settleAll = (value: unknown): Effect.Effect<unknown, unknown> =>
  isPending(value) ? Effect.flatMap(settleOnce(value), settleAll) : Effect.succeed(value)

const settleOnce = (value: unknown): Effect.Effect<unknown, unknown> => {
  if (Effect.isEffect(value)) return value as Effect.Effect<unknown, unknown>
  if (value instanceof HostWork) return fromWork(value)
  if (value instanceof Promise) return Effect.tryPromise({ try: () => value, catch: (error) => error })
  return Effect.succeed(value)
}

const isPending = (value: unknown): boolean =>
  Effect.isEffect(value) || value instanceof HostWork || value instanceof Promise

const outcome = (exit: Exit.Exit<unknown, unknown>): CallResult =>
  Exit.isSuccess(exit)
    ? { status: "success", value: exit.value }
    : Cause.hasInterruptsOnly(exit.cause)
      ? { status: "interrupted" }
      : { status: "failure", error: Cause.squash(exit.cause) }

// `after` never runs while the run is suspending: the call is detached, not ended.
const ended = <R2>(
  observed: ObservedCall,
  call: Call,
  after: After<R2> | undefined,
  result: CallResult,
): Effect.Effect<void, never, R2> => (after === undefined || call.suspending() ? Effect.void : after(observed, result))

// A hand-built Fn's HostWork as an Effect: stopping it calls `stop`, then waits for its `done`.
const fromWork = (work: HostWork): Effect.Effect<unknown, unknown> =>
  Effect.flatMap(Effect.context(), (context) =>
    Effect.callback<unknown, unknown>((resume) => {
      let ended = false
      let resolve: (() => void) | undefined
      const done = new Promise<void>((complete) => (resolve = complete))
      let stop: (() => void) | void
      try {
        stop = work.start(context, (settled) => {
          ended = true
          resolve?.()
          resume(
            settled.ok
              ? Effect.succeed(settled.value)
              : settled.error instanceof Interrupted
                ? Effect.interrupt
                : settled.error instanceof HostDefect
                  ? Effect.die(settled.error.error)
                  : Effect.fail(settled.error),
          )
        })
      } catch (error) {
        ended = true
        resume(Effect.die(error))
        return
      }
      if (ended) return
      return Effect.promise(async () => {
        if (typeof stop === "function") {
          try {
            stop()
          } catch {
            // A hand-built work's stop that throws never calls `done`: the interruption completes here.
            return
          }
        }
        await done
      })
    }),
  )

/**
 * A host function whose work keeps running across a suspend. `start` begins it and gives JSON data, kept in a saved
 * run; `wait(data)` runs right after, and again after a resume, for the result. `cancel(data)` runs only when the run
 * is interrupted, or ends with the work still running. The program always gets a promise.
 */
export const durableFn = <Data extends Json, R = never, const P extends Properties = {}>(options: {
  readonly start: (args: ReadonlyArray<any>, call: Call) => Effect.Effect<Data, unknown, R>
  readonly wait: (data: Data, call: DurableCall) => Effect.Effect<unknown, unknown, R>
  readonly cancel: (data: Data, call: DurableCall) => Effect.Effect<void, unknown, R>
  readonly properties?: P | undefined
}): DurableFn<R | Services<P>> => {
  const made = new DurableFn<R | Services<P>>(
    (args, call) => work(Effect.suspend(() => options.start(args, call))),
    (data, call) => work(Effect.suspend(() => options.wait(data as Data, call))),
    (data, call) => work(Effect.suspend(() => options.cancel(data as Data, call))),
    options.properties,
  )
  rawDurable.set(made, {
    start: options.start,
    wait: options.wait as RawDurable["wait"],
    cancel: options.cancel as RawDurable["cancel"],
  })
  return made
}

/**
 * A lazy object of host functions, for catalogs too large to build as objects. `keys(path, runId)` lists the names
 * under a path, for `Object.keys` and `for...in`; `resolve(path, runId)` gives the function a call reaches, or a
 * failure (see `missing`) the call throws. Both receive the calling run's (or concurrent session cell's) `runId`. Any
 * path can be read, so `ns.a.b` is a path whether or not anything is there.
 */
export const namespace = <R = never>(options: {
  readonly keys: (path: ReadonlyArray<string>, runId: string) => ReadonlyArray<string>
  readonly resolve: (path: ReadonlyArray<string>, runId: string) => Fn<R> | DurableFn<R> | HostFailure
}): Namespace<R> => new Namespace(options.keys, options.resolve)

/** A failure with its own diagnostic `kind` and `suggestions`, to throw or fail with from a host function. */
export const fail = (kind: string, message: string, suggestions?: ReadonlyArray<string>): HostFailure =>
  new HostFailure(kind, message, suggestions)

/** What `resolve` gives for a path with no function: calling it throws this failure. */
export const missing = (message: string, suggestions?: ReadonlyArray<string>, kind = "ExecutionFailure"): HostFailure =>
  new HostFailure(kind, message, suggestions)
