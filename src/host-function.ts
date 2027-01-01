export * as Host from "./host-function.js"

import type { Json } from "./data.js"
import {
  type Call as RunCall,
  type CallResult,
  DurableFn,
  type DurableCall as RunDurableCall,
  type ObservedCall as RunObservedCall,
  Fn,
  Getter,
  HostDefect,
  HostWork,
  Interrupted,
  Namespace,
  promiseWork,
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
export type DurableCall = Omit<RunDurableCall, "context">

/** A call an observed host function makes, with its arguments and where it was called from. */
export type ObservedCall = Call & {
  readonly args: ReadonlyArray<unknown>
  /** `[]` for a direct call, a namespace's resolved path, or a property's key and those below it. */
  readonly path: ReadonlyArray<string>
}

export type { CallResult, Snapshot, Type }
export { DurableFn, Fn, Getter, Namespace }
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
       * Without it, a suspend fails while a call is in progress. A predicate decides per call, from the arguments as
       * they crossed to the host; it is called once, when the call is queued, and the saved call keeps its answer. It
       * must be synchronous, fast and pure, and must not mutate the arguments: they are the call's own.
       */
      readonly idempotent?: boolean | ((args: ReadonlyArray<unknown>) => boolean)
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
    options.type === "async"
      ? typeof options.idempotent === "function"
        ? options.idempotent
        : options.idempotent === true
      : false,
    options.snapshot,
    options.constructible === true,
    options.takesFunctions === true,
    options.source,
    options.properties,
  )

export type GetterOptions = {
  /** Whether the property is enumerable on the object. Defaults to `true`. */
  readonly enumerable?: boolean
  readonly snapshot?: Snapshot | undefined
}

/**
 * A lazy property getter backed by a synchronous host function: `f` is called only when the program reads the
 * property, and may return a value or a Promise (which suspends the read until it settles).
 */
export const getter = (f: (call: Call) => unknown, options: GetterOptions = {}): Getter =>
  new Getter(
    new Fn(
      (_args, call) => {
        const result = f(call)
        return result instanceof Promise ? promiseWork(result) : result
      },
      "sync",
      false,
      options.snapshot,
      false,
      false,
      f,
    ),
    options.enumerable ?? true,
  )

/** Hooks around every call of an observed host function. A failing `before` stops the call. */
export type ObserveHooks = {
  readonly before?: ((call: ObservedCall) => void | Promise<void>) | undefined
  readonly after?: ((call: ObservedCall, result: CallResult) => void | Promise<void>) | undefined
}

/** What `observe` accepts: a host function, a durable function, a getter, a namespace, or a plain JS function. */
export type Observable = Fn | DurableFn | Getter | Namespace | ((...args: Array<any>) => unknown)

/**
 * An observed host function: observing keeps the function's kind. A union is observed as a union of what each kind
 * observes, and a plain JS function, lowered to a `Fn` (see `observe`), is observed as one.
 */
export type Observed<T> =
  T extends Fn<any>
    ? Fn
    : T extends DurableFn<any>
      ? DurableFn
      : T extends Getter<any>
        ? Getter
        : T extends Namespace<any>
          ? Namespace
          : T extends (...args: any) => any
            ? Fn
            : never

/**
 * Wraps a host function so `before` runs before each call and `after` sees how it ended, once. Observe-only: the
 * arguments, the result and every option stay the function's own. `Host.observe(fn, {})` is `fn` itself.
 *
 * A durable function's `before` runs once, before `start`, and never on a resume; `after` runs when `wait` ends, or
 * when `cancel` ends a call `wait` did not report. A namespace's calls carry their resolved path, and function
 * members of properties are observed too, each key appended to the path. A plain JS function is lowered as a plain
 * host global is: `sync`, taking functions, with its own name and length.
 */
export const observe = <T extends Observable>(value: T, hooks: ObserveHooks): Observed<T> => {
  if (hooks.before === undefined && hooks.after === undefined) return value as unknown as Observed<T>
  return observeValue(value, hooks, [], new Set()) as Observed<T>
}

type RawPhase = (args: ReadonlyArray<unknown>, call: Call) => unknown
type RawDurablePhase = (data: unknown, call: DurableCall) => unknown

const observeValue = (value: unknown, hooks: ObserveHooks, path: ReadonlyArray<string>, seen: Set<object>): unknown => {
  if (value instanceof Fn) return observeFn(value, hooks, path, seen)
  if (value instanceof DurableFn) return observeDurable(value, hooks, path, seen)
  if (value instanceof Getter) return observeGetter(value, hooks, path, seen)
  if (value instanceof Namespace) return observeNamespace(value, hooks, path, seen)
  if (typeof value === "function") return observeFn(lower(value), hooks, path, seen)
  return value
}

const observeGetter = (getter: Getter<any>, hooks: ObserveHooks, path: ReadonlyArray<string>, seen: Set<object>): Getter =>
  new Getter(observeFn(getter.fn, hooks, path, seen), getter.enumerable)

const observeFn = (fn: Fn<any>, hooks: ObserveHooks, path: ReadonlyArray<string>, seen: Set<object>): Fn =>
  new Fn(
    (args, call) => observedRun(fn.type, observedCall(call, args, path), call, fn.run, hooks),
    fn.type,
    fn.idempotent,
    fn.snapshot,
    fn.constructible,
    fn.takesFunctions,
    fn.source ?? fn.run,
    observeProperties(fn.properties, hooks, path, seen),
  ) as Fn

const observeDurable = (
  fn: DurableFn<any>,
  hooks: ObserveHooks,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): DurableFn =>
  new DurableFn(
    (args, call) => startRun(args, call as Call, fn.start as RawPhase, hooks, path),
    (data, call) => waitRun(data, call as DurableCall, fn.wait as RawDurablePhase, hooks, path),
    (data, call) => cancelRun(data, call as DurableCall, fn.cancel as RawDurablePhase, hooks, path),
    observeProperties(fn.properties, hooks, path, seen),
  )

const observeNamespace = (
  ns: Namespace<any>,
  hooks: ObserveHooks,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Namespace =>
  new Namespace(
    (at, runId) => ns.keys(at, runId),
    (at, runId) => {
      const found = ns.resolve(at, runId)
      if (found instanceof HostFailure) return found
      return observeValue(found, hooks, [...path, ...at], seen) as Fn | DurableFn
    },
  )

// Observes the function-valued members of a properties object, keeping every key in its order. A value with nothing
// to observe is kept as it is.
const observeProperties = (
  properties: Readonly<Record<string, unknown>> | undefined,
  hooks: ObserveHooks,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Readonly<Record<string, unknown>> | undefined =>
  properties === undefined ? undefined : (observeMembers(properties, hooks, path, seen) as Readonly<Record<string, unknown>>)

const observeMembers = (members: object, hooks: ObserveHooks, path: ReadonlyArray<string>, seen: Set<object>): object => {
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

const observeMember = (value: unknown, hooks: ObserveHooks, path: ReadonlyArray<string>, seen: Set<object>): unknown => {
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
const lower = (value: Function): Fn => {
  const entries = Object.entries(value)
  return fn(
    (args) => value(...args),
    {
      takesFunctions: true,
      source: value,
      ...(entries.length > 0 ? { properties: Object.fromEntries(entries) } : {}),
    },
  ) as Fn
}

const observedCall = (call: Call, args: ReadonlyArray<unknown>, path: ReadonlyArray<string>): ObservedCall => ({
  key: call.key,
  args,
  path,
  suspending: call.suspending,
  get signal() {
    return call.signal
  },
})

// The object a durable call's `before` saw in `start`, kept on the driver by call id so a rebuilt wrapper (a round
// trip, a namespace lookup) still gives `after` the same one. A run resumed into a fresh runtime has no `start`, so
// `wait` or `cancel` builds a fresh object there: identity cannot hold across a resume.
const durableObserved = (call: DurableCall, path: ReadonlyArray<string>): ObservedCall => {
  const seen = call.observed?.get()
  if (seen !== undefined) return seen
  const observed = observedCall(call, call.args, path)
  // The Promise API's call has no `context`; the driver keeps whatever shape this API's hooks are given.
  call.observed?.set(observed as unknown as RunObservedCall)
  return observed
}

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
  call: Call,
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
  call: Call,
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
  call: Call,
  hooks: ObserveHooks,
  final: Settled,
  done: (settled: Settled) => void,
  result: CallResult = outcome(final),
): (() => void) | undefined => {
  let endedHook: void | Promise<void>
  try {
    endedHook = runAfter(observed, call, hooks, result)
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

// One durable phase as work: wait for `before` if there is one, run the phase, settle what it gave through its
// pending layers, then give how it ended to `report` (`undefined` means this end is not reported) before settling
// with it. A failing or unfinished `before` ends the call as it is, with no `after` and without running the phase.
const phase = (
  observed: ObservedCall,
  call: Call,
  hooks: ObserveHooks,
  before: void | Promise<void>,
  run: () => unknown,
  report: (settled: Settled) => CallResult | undefined,
  mark?: () => void,
): HostWork =>
  new HostWork((context, done) => {
    let stopped = false
    let ended = false
    // Whether `before` finished and the phase started: a stop before then is not the phase's end, so it reports
    // nothing. `wait` and `cancel` have no `before` and begin at once.
    let began = false
    let waitingOnWork = false
    let stopInner: (() => void) | void
    let stopAfter: (() => void) | undefined

    const close = (settled: Settled): void => {
      if (ended) return
      ended = true
      const final: Settled = stopped ? { ok: false, error: new Interrupted() } : settled
      const shown = began ? report(final) : undefined
      if (shown === undefined) return done(final)
      mark?.()
      stopAfter = completeAfter(observed, call, hooks, final, done, shown)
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
            if (settled.ok && isPending(settled.value)) return settle(settled.value)
            close(settled)
          })
          if (!localDone && !ended) stopInner = stop
        } catch (error) {
          close({ ok: false, error })
        }
        return
      }
      if (next instanceof Promise) {
        next.then(
          (settled) => {
            if (ended) return
            if (isPending(settled)) return settle(settled)
            close({ ok: true, value: settled })
          },
          (error) => {
            if (!ended) close({ ok: false, error })
          },
        )
        return
      }
      close({ ok: true, value: next })
    }

    const begin = (): void => {
      began = true
      let value: unknown
      try {
        value = run()
      } catch (error) {
        return close({ ok: false, error })
      }
      settle(value)
    }

    if (before instanceof Promise) {
      before.then(
        () => {
          if (!ended) begin()
        },
        // A failing `before` stops the call: no phase, no data, no after.
        (error) => {
          if (ended) return
          ended = true
          done({ ok: false, error })
        },
      )
    } else begin()

    return () => {
      if (ended) return stopAfter?.()
      stopped = true
      if (typeof stopInner === "function") {
        try {
          stopInner()
        } catch {
          // A hand-built work's stop that throws never calls `done`: settle now, once, as the stop would have.
          return close({ ok: false, error: new Interrupted() })
        }
      }
      // A HostWork's cleanup is waited for: its `done` reports the interruption.
      if (waitingOnWork) return
      close({ ok: false, error: new Interrupted() })
    }
  })

// A durable `start`: `before` once, then the raw start. A failing start reports `after(failure)`.
const startRun = (
  args: ReadonlyArray<unknown>,
  call: Call,
  run: RawPhase,
  hooks: ObserveHooks,
  path: ReadonlyArray<string>,
): unknown => {
  const observed = observedCall(call, args, path)
  call.observed?.set(observed as unknown as RunObservedCall)
  return phase(
    observed,
    call,
    hooks,
    hooks.before?.(observed),
    () => run(args, call),
    // A success ends the call in `wait`, which reports it; a suspend detaches the start, so it reports nothing.
    (settled) => (settled.ok || call.suspending() ? undefined : outcome(settled)),
  )
}

// A durable `wait`: its end is the call's end, unless the run is suspending, which detaches it. The driver's call
// records the report, so a wrapper rebuilt by a round trip or a namespace lookup still knows.
const waitRun = (
  data: unknown,
  call: DurableCall,
  run: RawDurablePhase,
  hooks: ObserveHooks,
  path: ReadonlyArray<string>,
): unknown => {
  const observed = durableObserved(call, path)
  return phase(
    observed,
    call,
    hooks,
    undefined,
    () => run(data, call),
    (settled) => (call.suspending() ? undefined : outcome(settled)),
    // Only an `after` needs to know `wait` reported, so a call without one records nothing.
    hooks.after === undefined ? undefined : () => call.reported.set(),
  )
}

// A durable `cancel`: it always runs on a real abort, and reports `interrupted` only for a call `wait` did not
// report.
const cancelRun = (
  data: unknown,
  call: DurableCall,
  run: RawDurablePhase,
  hooks: ObserveHooks,
  path: ReadonlyArray<string>,
): unknown => {
  const observed = durableObserved(call, path)
  return phase(
    observed,
    call,
    hooks,
    undefined,
    () => run(data, call),
    () => (hooks.after === undefined || call.reported.get() ? undefined : { status: "interrupted" }),
    hooks.after === undefined ? undefined : () => call.reported.set(),
  )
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
 * A lazy object of host functions, for catalogs too large to build as objects. `keys(path, runId)` lists the names
 * under a path, for `Object.keys` and `for...in`; `resolve(path, runId)` gives the function a call reaches, or a
 * failure (see `missing`) the call throws. Both receive the calling run's (or concurrent session cell's) `runId`. Any
 * path can be read, so `ns.a.b` is a path whether or not anything is there.
 */
export const namespace = (options: {
  readonly keys: (path: ReadonlyArray<string>, runId: string) => ReadonlyArray<string>
  readonly resolve: (path: ReadonlyArray<string>, runId: string) => Fn | DurableFn | HostFailure
}): Namespace => new Namespace(options.keys, options.resolve)

/** A failure with its own diagnostic `kind` and `suggestions`, to throw from a host function. */
export const fail = (kind: string, message: string, suggestions?: ReadonlyArray<string>): HostFailure =>
  new HostFailure(kind, message, suggestions)

/** What `resolve` gives for a path with no function: calling it throws this failure. */
export const missing = (message: string, suggestions?: ReadonlyArray<string>, kind = "ExecutionFailure"): HostFailure =>
  new HostFailure(kind, message, suggestions)
