export * as Host from "./host-function.js"

import { Cause, Effect, Exit } from "effect"
import type { Json } from "../data.js"
import {
  type Call,
  type CallResult,
  DurableFn,
  type DurableCall,
  Fn,
  HostDefect,
  HostWork,
  Interrupted,
  Namespace,
  type ObservedCall,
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
export { DurableFn, Fn, Namespace }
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
       * key. Without it, a suspend fails while a call is in progress.
       */
      readonly idempotent?: boolean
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
    options.type === "async" && options.idempotent === true,
    options.snapshot,
    options.constructible === true,
    options.takesFunctions === true,
    options.source ?? f,
    options.properties,
  )
  raw.set(made, f)
  return made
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

/** An observed host function: the services its hooks need join the ones it already had. */
export type Observed<T, R = never> = T extends Fn<infer R1> ? Fn<R1 | R> : never

/**
 * Wraps a host function so `before` runs before each call and `after` sees how it ended, once. Observe-only: the
 * arguments, the result and every option stay the function's own. `Host.observe(fn, {})` is `fn` itself. Only
 * `Host.Fn` is observed for now; durable functions and namespaces come later.
 */
export const observe = <T extends Fn<any>, R1 = never, R2 = never>(
  fn: T,
  hooks: ObserveHooks<R1, R2>,
): Observed<T, R1 | R2> => {
  if (!(fn instanceof Fn)) throw new TypeError("Host.observe supports Host.Fn only for now.")
  if (hooks.before === undefined && hooks.after === undefined) return fn as unknown as Observed<T, R1 | R2>
  const rawFn = raw.get(fn) ?? ((args: ReadonlyArray<unknown>, call: Call) => fn.run(args, call))
  return new Fn(
    (args, call) => {
      const observed: ObservedCall = {
        key: call.key,
        args,
        path: [],
        suspending: call.suspending,
        get signal() {
          return call.signal
        },
        context: call.context,
      }
      return adapt(observedRun(fn.type, observed, call, rawFn, hooks))
    },
    fn.type,
    fn.idempotent,
    fn.snapshot,
    fn.constructible,
    fn.takesFunctions,
    fn.source ?? fn.run,
    fn.properties,
  ) as Observed<T, R1 | R2>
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
}): DurableFn<R | Services<P>> =>
  new DurableFn<R | Services<P>>(
    (args, call) => work(Effect.suspend(() => options.start(args, call))),
    (data, call) => work(Effect.suspend(() => options.wait(data as Data, call))),
    (data, call) => work(Effect.suspend(() => options.cancel(data as Data, call))),
    options.properties,
  )

/**
 * A lazy object of host functions, for catalogs too large to build as objects. `keys(path)` lists the names under a
 * path, for `Object.keys` and `for...in`; `resolve(path)` gives the function a call reaches, or a failure (see
 * `missing`) the call throws. Any path can be read, so `ns.a.b` is a path whether or not anything is there.
 */
export const namespace = <R = never>(options: {
  readonly keys: (path: ReadonlyArray<string>) => ReadonlyArray<string>
  readonly resolve: (path: ReadonlyArray<string>) => Fn<R> | DurableFn<R> | HostFailure
}): Namespace<R> => new Namespace(options.keys, options.resolve)

/** A failure with its own diagnostic `kind` and `suggestions`, to throw or fail with from a host function. */
export const fail = (kind: string, message: string, suggestions?: ReadonlyArray<string>): HostFailure =>
  new HostFailure(kind, message, suggestions)

/** What `resolve` gives for a path with no function: calling it throws this failure. */
export const missing = (message: string, suggestions?: ReadonlyArray<string>, kind = "ExecutionFailure"): HostFailure =>
  new HostFailure(kind, message, suggestions)
