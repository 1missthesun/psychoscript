export * as Host from "./host-function.js"

import type { Json } from "./data.js"
import {
  type Call as RunCall,
  type CallResult,
  DurableFn,
  Fn,
  HostDefect,
  HostWork,
  Interrupted,
  Namespace,
  type Settled,
  type Snapshot,
  type Type,
} from "./runtime/contract.js"
import { HostFailure } from "./runtime/model.js"

// Host functions a program calls as globals. Arguments cross into the host as copies (`Date`, `Map`, `Set`,
// `Uint8Array`, `URL`, `Headers`, errors, plain data), and results cross back the same way; a function inside a
// result is callable too. A host function returns a value or a Promise, or throws.

/** What every call of a host function gets. */
export type Call = Omit<RunCall, "context">

/** What every call of a durable function gets: also the arguments it was called with, as they crossed. */
export type DurableCall = Call & { readonly args: ReadonlyArray<unknown> }

/** A call an observed host function makes, with its arguments and where it was called from. */
export type ObservedCall = Call & {
  readonly args: ReadonlyArray<unknown>
  /** `[]` for a direct call; a namespace's path and a property's key come later. */
  readonly path: ReadonlyArray<string>
}

export type { CallResult, Snapshot, Type }
export { DurableFn, Fn, Namespace }
export { functionMarker } from "./runtime/contract.js"

export type Options =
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
      readonly properties?: Readonly<Record<string, unknown>> | undefined
    }
  | {
      readonly type: "async"
      /**
       * Safe to run twice: a suspend aborts a call in progress, and the resumed run calls it again with the same key.
       * Without it, a suspend fails while a call is in progress.
       */
      readonly idempotent?: boolean
      readonly snapshot?: Snapshot | undefined
      readonly constructible?: boolean
      readonly takesFunctions?: boolean
      readonly source?: Function
      readonly properties?: Readonly<Record<string, unknown>> | undefined
    }

export { HostFailure as Failure }

/** A host function: `f` gets the program's arguments, as they crossed, and the call, and returns a value or a Promise. */
export const fn = (f: (args: ReadonlyArray<any>, call: Call) => unknown, options: Options = {}): Fn =>
  new Fn(
    f,
    options.type ?? "sync",
    options.type === "async" && options.idempotent === true,
    options.snapshot,
    options.constructible === true,
    options.takesFunctions === true,
    options.source,
    options.properties,
  )

/** Hooks around every call of an observed host function. A failing `before` stops the call. */
export type ObserveHooks = {
  readonly before?: ((call: ObservedCall) => void | Promise<void>) | undefined
  readonly after?: ((call: ObservedCall, result: CallResult) => void | Promise<void>) | undefined
}

/** An observed host function: observing keeps the function's type. */
export type Observed<T extends Fn<any>> = T

/**
 * Wraps a host function so `before` runs before each call and `after` sees how it ended, once. Observe-only: the
 * arguments, the result and every option stay the function's own. `Host.observe(fn, {})` is `fn` itself. Only
 * `Host.Fn` is observed for now; durable functions and namespaces come later.
 */
export const observe = <T extends Fn<any>>(fn: T, hooks: ObserveHooks): Observed<T> => {
  if (!(fn instanceof Fn)) throw new TypeError("Host.observe supports Host.Fn only for now.")
  if (hooks.before === undefined && hooks.after === undefined) return fn
  return new Fn(
    (args, call) => observedRun(fn.type, observedCall(call, args), call, fn.run, hooks),
    fn.type,
    fn.idempotent,
    fn.snapshot,
    fn.constructible,
    fn.takesFunctions,
    fn.source ?? fn.run,
    fn.properties,
  ) as T
}

const observedCall = (call: RunCall, args: ReadonlyArray<unknown>): ObservedCall => ({
  key: call.key,
  args,
  path: [],
  suspending: call.suspending,
  get signal() {
    return call.signal
  },
})

// One call: `before`, the function, and `after` when it really ends. A sync function with sync hooks stays synchronous;
// anything else leaves the program a value, a pending promise, or work to block on.
const observedRun = (
  type: Type,
  observed: ObservedCall,
  call: RunCall,
  raw: (args: ReadonlyArray<unknown>, call: RunCall) => unknown,
  hooks: ObserveHooks,
): unknown => (type === "async" ? asyncRun(observed, call, raw, hooks) : syncRun(observed, call, raw, hooks))

const syncRun = (
  observed: ObservedCall,
  call: RunCall,
  raw: (args: ReadonlyArray<unknown>, call: RunCall) => unknown,
  hooks: ObserveHooks,
): unknown => {
  const early = hooks.before?.(observed)
  if (early instanceof Promise) return gated("sync", early, observed, call, raw, hooks)
  let value: unknown
  try {
    value = raw(observed.args, call)
  } catch (error) {
    return failureAfter(error, observed, call, hooks)
  }
  // A sync call that gave a Promise is still pending: the program gets a promise at once, and `after` waits for it.
  if (value instanceof Promise) return announce(pending(value, observed, call, hooks))
  // A HostWork blocks through its first layer; if that gives another pending value, the program gets a promise for it.
  if (value instanceof HostWork) return pending(value, observed, call, hooks, false)
  return successAfter(value, observed, call, hooks)
}

const asyncRun = (
  observed: ObservedCall,
  call: RunCall,
  raw: (args: ReadonlyArray<unknown>, call: RunCall) => unknown,
  hooks: ObserveHooks,
): unknown => {
  const early = hooks.before?.(observed)
  if (early instanceof Promise) return gated("async", early, observed, call, raw, hooks)
  let value: unknown
  try {
    value = raw(observed.args, call)
  } catch (error) {
    return failureAfter(error, observed, call, hooks)
  }
  return pending(value, observed, call, hooks)
}

// A hook result: void is done, a Promise is waited for.
const successAfter = (value: unknown, observed: ObservedCall, call: RunCall, hooks: ObserveHooks): unknown => {
  const ended = runAfter(observed, call, hooks, { status: "success", value })
  return ended instanceof Promise ? waited(ended, { ok: true, value }) : value
}

const failureAfter = (error: unknown, observed: ObservedCall, call: RunCall, hooks: ObserveHooks): unknown => {
  const ended = runAfter(observed, call, hooks, { status: "failure", error })
  if (ended instanceof Promise) return waited(ended, { ok: false, error })
  throw error
}

// A work that settles with what `before` gave, then runs the call through the same watcher a sync result uses.
const gated = (
  type: "sync" | "async",
  before: Promise<void>,
  observed: ObservedCall,
  call: RunCall,
  raw: (args: ReadonlyArray<unknown>, call: RunCall) => unknown,
  hooks: ObserveHooks,
): HostWork =>
  new HostWork((context, done) => {
    let ended = false
    let stopChild: (() => void) | void = undefined

    const finish = (settled: Settled): void => {
      if (ended) return
      ended = true
      done(settled)
    }

    const settle = (value: unknown): void => {
      if (ended) return
      const child = pending(value, observed, call, hooks, type === "async")
      const stop = child.start(context, finish)
      if (!ended) stopChild = stop
    }

    before.then(
      () => {
        if (ended) return
        let value: unknown
        try {
          value = raw(observed.args, call)
        } catch (error) {
          return settle(rejected(error))
        }
        // A sync call that gave a Promise is still pending: the program gets a promise at once, and `after` waits for it.
        if (type === "sync" && value instanceof Promise) {
          ended = true
          return done({ ok: true, value: pending(value, observed, call, hooks) })
        }
        settle(value)
      },
      // A failing `before` stops the call, and `after` does not run.
      (error) => finish({ ok: false, error }),
    )

    return () => {
      if (ended) return
      if (typeof stopChild === "function") return stopChild()
      // Stopped while `before` was running: the call never began.
      ended = true
      done({ ok: false, error: new Interrupted() })
    }
  })

// What a sync call leaves pending the program's promise: a work that waits for the end and fires `after` there.
const pending = (
  value: unknown,
  observed: ObservedCall,
  call: RunCall,
  hooks: ObserveHooks,
  deep = true,
): HostWork => {
  // The driver starts this work a step later, and a Promise that rejects in between would be unhandled: this marks it
  // observed without changing what the watcher sees.
  if (value instanceof Promise) value.catch(() => {})
  return new HostWork((context, done) => {
    let stopped = false
    let ended = false
    let waitingOnWork = false
    let stopInner: (() => void) | void = undefined
    let stopAfter: (() => void) | undefined

    const finish = (settled: Settled): void => {
      if (ended) return
      ended = true
      const final: Settled = stopped ? { ok: false, error: new Interrupted() } : settled
      stopAfter = completeAfter(observed, call, hooks, final, done)
    }

    const settle = (next: unknown): void => {
      if (ended) return
      waitingOnWork = next instanceof HostWork
      if (next instanceof HostWork) {
        let localDone = false
        try {
          const stop = next.start(context, (settled) => {
            localDone = true
            stopInner = undefined
            if (ended) return
            if (stopped) return finish(settled)
            if (settled.ok && isPending(settled.value)) {
              if (deep) return settle(settled.value)
              ended = true
              return done({ ok: true, value: pending(settled.value, observed, call, hooks) })
            }
            finish(settled)
          })
          if (!localDone && !ended) stopInner = stop
        } catch (error) {
          finish({ ok: false, error })
        }
        return
      }
      if (next instanceof Promise) {
        next.then(
          (settled) => {
            if (ended || stopped) return
            if (isPending(settled)) {
              if (deep) return settle(settled)
              ended = true
              return done({ ok: true, value: pending(settled, observed, call, hooks) })
            }
            finish({ ok: true, value: settled })
          },
          (error) => {
            if (!ended && !stopped) finish({ ok: false, error })
          },
        )
        return
      }
      finish({ ok: true, value: next })
    }

    settle(value)

    return () => {
      if (ended) return stopAfter?.()
      stopped = true
      if (typeof stopInner === "function") {
        try {
          stopInner()
        } catch {
          // A hand-built work's stop that throws never calls `done`: settle now, once, as the stop would have.
          return finish({ ok: false, error: new Interrupted() })
        }
      }
      // A HostWork's cleanup is waited for, like the Effect API's: its `done` reports the interruption.
      if (waitingOnWork) return
      finish({ ok: false, error: new Interrupted() })
    }
  })
}

// A work the program blocks on just long enough to be handed a promise for `value`.
const announce = (value: HostWork): HostWork => new HostWork((_, done) => void done({ ok: true, value }))

// A work that settles with a failure, so a caught throw takes the same path as a result.
const rejected = (error: unknown): HostWork => new HostWork((_, done) => void done({ ok: false, error }))

// A work that waits for an async hook, then settles with the call's result.
const waited = (wait: Promise<void>, settled: Settled): HostWork =>
  new HostWork((_, done) => {
    let ended = false
    const finish = (result: Settled) => {
      if (ended) return
      ended = true
      done(result)
    }
    wait.then(
      () => finish(settled),
      (error) => finish({ ok: false, error }),
    )
    // The hook was already called; stopping the run only stops waiting for it.
    return () => finish({ ok: false, error: new Interrupted() })
  })

const runAfter = (
  observed: ObservedCall,
  call: RunCall,
  hooks: ObserveHooks,
  result: CallResult,
): void | Promise<void> => {
  // `after` never runs while the run is suspending: the call is detached, not ended.
  if (hooks.after === undefined || call.suspending()) return
  return hooks.after(observed, result)
}

// Runs `after` and gives `done` its result, unless the run stops first: a hook still running is given up on.
const completeAfter = (
  observed: ObservedCall,
  call: RunCall,
  hooks: ObserveHooks,
  final: Settled,
  done: (settled: Settled) => void,
): (() => void) | undefined => {
  let endedHook: void | Promise<void>
  try {
    endedHook = runAfter(observed, call, hooks, outcome(final))
  } catch (error) {
    done({ ok: false, error })
    return
  }
  if (!(endedHook instanceof Promise)) {
    done(final)
    return
  }
  let finished = false
  const settle = (result: Settled) => {
    if (finished) return
    finished = true
    done(result)
  }
  endedHook.then(
    () => settle(final),
    (error) => settle({ ok: false, error }),
  )
  return () => settle({ ok: false, error: new Interrupted() })
}

const isPending = (value: unknown): boolean => value instanceof Promise || value instanceof HostWork

const outcome = (settled: Settled): CallResult =>
  settled.ok
    ? { status: "success", value: settled.value }
    : settled.error instanceof Interrupted
      ? { status: "interrupted" }
      : settled.error instanceof HostDefect
        ? { status: "failure", error: settled.error.error }
        : { status: "failure", error: settled.error }

/**
 * A host function whose work keeps running across a suspend. `start` begins it and gives JSON data, kept in a saved
 * run; `wait(data)` runs right after, and again after a resume, for the result. `cancel(data)` runs only when the run
 * is aborted, or ends with the work still running. The program always gets a promise.
 */
export const durableFn = <Data extends Json>(options: {
  readonly start: (args: ReadonlyArray<any>, call: Call) => Data | Promise<Data>
  readonly wait: (data: Data, call: DurableCall) => unknown
  readonly cancel: (data: Data, call: DurableCall) => void | Promise<void>
  readonly properties?: Readonly<Record<string, unknown>> | undefined
}): DurableFn =>
  new DurableFn(
    (args, call) => options.start(args, call),
    (data, call) => options.wait(data as Data, call),
    (data, call) => options.cancel(data as Data, call),
    options.properties,
  )

/**
 * A lazy object of host functions, for catalogs too large to build as objects. `keys(path)` lists the names under a
 * path, for `Object.keys` and `for...in`; `resolve(path)` gives the function a call reaches, or a failure (see
 * `missing`) the call throws. Any path can be read, so `ns.a.b` is a path whether or not anything is there.
 */
export const namespace = (options: {
  readonly keys: (path: ReadonlyArray<string>) => ReadonlyArray<string>
  readonly resolve: (path: ReadonlyArray<string>) => Fn | DurableFn | HostFailure
}): Namespace => new Namespace(options.keys, options.resolve)

/** A failure with its own diagnostic `kind` and `suggestions`, to throw from a host function. */
export const fail = (kind: string, message: string, suggestions?: ReadonlyArray<string>): HostFailure =>
  new HostFailure(kind, message, suggestions)

/** What `resolve` gives for a path with no function: calling it throws this failure. */
export const missing = (message: string, suggestions?: ReadonlyArray<string>, kind = "ExecutionFailure"): HostFailure =>
  new HostFailure(kind, message, suggestions)
