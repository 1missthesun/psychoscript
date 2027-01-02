import type { HostFailure } from "./model.js"

// The host-call contract the interpreter runs on. It knows nothing about Effect: a host function is called as
// `run(args, call)` and returns a value, a Promise, or `HostWork`, or throws. The Effect API (see `host-function.ts`)
// wraps its functions into this contract before the interpreter sees them.

/** What every call of a host function gets. */
export type Call = {
  /** The call's key, `<runId>:<callId>`: the same across a suspended run's resumes. */
  readonly key: string
  /** Whether the run is being suspended: an interruption now detaches the call instead of ending it. */
  readonly suspending: () => boolean
  /** Aborted when the call is stopped: the run ended, was interrupted, or is being suspended. */
  readonly signal: AbortSignal
  /** The run's opaque context, as given to `execute`, `run` or `resume`. */
  readonly context: unknown
  /**
   * Where the driver keeps the object an observed durable call's `before` saw (see `ObservedSlot`); absent when no
   * driver made the call. `start` puts it, and `wait` or `cancel` take it, so `after` sees the same object.
   */
  readonly observed?: ObservedSlot | undefined
}

/**
 * The object an observed durable call's `before` saw, kept by the driver by call id, not in a wrapper: a
 * round-tripped run rebuilds host functions mid-run, and a namespace builds fresh wrappers per lookup. A resumed run
 * in a fresh runtime has none, because no `start` ran there; `wait` or `cancel` then builds a fresh object, so the
 * identity holds within a run but not across a resume.
 */
export type ObservedSlot = {
  /** The object this call's `start` gave `before` in this runtime, if a `start` ran. */
  readonly get: () => ObservedCall | undefined
  /** Keeps the object `before` saw, so `wait` or `cancel` gives `after` the same one. */
  readonly set: (call: ObservedCall) => void
}

/**
 * Whether a durable call's `wait` already reported its end to an observer's `after` (see `Host.observe`). The driver
 * keeps it by call id, not in a wrapper: a round-tripped run rebuilds host functions mid-run, and a namespace builds
 * fresh wrappers per lookup. `cancel` reports `interrupted` only when `wait` did not.
 */
export type Reported = {
  /** Whether `wait` has ended and reported this call's end. */
  readonly get: () => boolean
  /** Records that `wait` has ended and reported this call's end. */
  readonly set: () => void
}

/** What every call of a durable function gets: also the arguments it was called with, as they crossed. */
export type DurableCall = Call & {
  readonly args: ReadonlyArray<unknown>
  /** Whether `wait` already reported the call's end; see `Reported`. */
  readonly reported: Reported
}

/** A call an observed host function makes, with its arguments and where it was called from. */
export type ObservedCall = Call & {
  readonly args: ReadonlyArray<unknown>
  /** `[]` for a direct call; a namespace's path and a property's key come later. */
  readonly path: ReadonlyArray<string>
}

/** How an observed call ended. */
export type CallResult =
  | { readonly status: "success"; readonly value: unknown }
  | { readonly status: "failure"; readonly error: unknown }
  | { readonly status: "interrupted" }

/**
 * Lets a saved run keep the functions inside values a host function returned: `encode` gets such a value and gives
 * plain data (JSON values and `Uint8Array`s); `decode` gets that data back on resume and gives a value of the same
 * shape, whose functions the program's copies call from then on. Without it, those functions are lost on resume.
 */
export type Snapshot = {
  readonly encode: (value: unknown) => unknown
  readonly decode: (data: unknown) => unknown
}

/**
 * How a call reaches the program:
 * - `sync`: the program waits for the function; a returned Promise reaches the program as a promise.
 * - `async`: the program gets a promise at once, and the function runs once the program's current step ends.
 * - `sync-thenable`: as `sync`, and an object result also has hidden `then`, `catch` and `finally`, so the program can
 *   use it directly or await it.
 */
export type Type = "sync" | "async" | "sync-thenable"

/** How host work ended. */
export type Settled = { readonly ok: true; readonly value: unknown } | { readonly ok: false; readonly error: unknown }

/**
 * Host work that starts only when the driver runs it, and that the run waits for when it stops it: `start` begins it
 * with the run's context, calls `done` once (possibly at once) when it ends, and may return a function that asks it to
 * stop. A blocking call that returns it makes the program wait for it.
 */
export class HostWork {
  constructor(readonly start: (context: unknown, done: (settled: Settled) => void) => (() => void) | void) {}
}

/**
 * The abort controller of a call that returned a Promise or `HostWork`, for calls the VM makes before the driver adopts
 * their work: the driver aborts it when it stops the call.
 */
export const promiseControllers = new WeakMap<object, () => AbortController | undefined>()

/** A host failure that is a defect, not a failure the host meant: it gets the call's source location. */
export class HostDefect {
  constructor(readonly error: unknown) {}
}

/** Host work, or a run, that was interrupted. */
export class Interrupted extends Error {
  override readonly name = "Interrupted"
  constructor() {
    super("Interrupted")
  }
}

/**
 * What a program function in a host call's argument or in the run's result crosses as under
 * `translate: { functions: "mark" }`: one symbol for every function, with nothing to call, so a host sees where the
 * functions were (`value === Host.functionMarker`). It cannot be passed back to the program.
 */
export const functionMarker: unique symbol = Symbol("psychoscript.function")

/**
 * Whether a host function is safe to run twice: always, never, or decided per call from the arguments it was called
 * with. A predicate is called once, when the call is queued, and its answer is saved with the call. It must be
 * synchronous, fast and pure, and must not mutate the arguments: they are the call's own.
 */
export type Idempotent = boolean | ((args: ReadonlyArray<unknown>) => boolean)

/** A host function; see `Host.fn`. */
export class Fn<R = never> {
  declare readonly requirements?: (_: never) => R
  constructor(
    readonly run: (args: ReadonlyArray<unknown>, call: Call) => unknown,
    readonly type: Type,
    readonly idempotent: Idempotent,
    readonly snapshot: Snapshot | undefined,
    readonly constructible = false,
    readonly takesFunctions = false,
    /** The function the program sees the name and length of, when `run` wraps it. */
    readonly source?: Function,
    /** Own properties attached to the function in the program (methods, nested objects, constants). */
    readonly properties?: Readonly<Record<string, unknown>>,
  ) {}
}

/** A host function whose work keeps running across a suspend; see `Host.durableFn`. Each part returns as `Fn.run`. */
export class DurableFn<R = never> {
  declare readonly requirements?: (_: never) => R
  constructor(
    readonly start: (args: ReadonlyArray<unknown>, call: Call) => unknown,
    readonly wait: (data: unknown, call: DurableCall) => unknown,
    readonly cancel: (data: unknown, call: DurableCall) => unknown,
    /** Own properties attached to the function in the program (methods, nested objects, constants). */
    readonly properties?: Readonly<Record<string, unknown>>,
  ) {}
}

/** A lazy property getter backed by a synchronous host function; see `Host.getter`. */
export class Getter<R = never> {
  declare readonly requirements?: (_: never) => R
  constructor(
    readonly fn: Fn<R>,
    readonly enumerable = true,
  ) {}
}

/** Wraps a Promise as blocking `HostWork`, so a sync host call (like `Host.getter`) waits for its resolved value. */
export const promiseWork = (promise: Promise<unknown>): HostWork => {
  // The driver starts this work on the next turn; mark it observed so an early rejection is not unhandled.
  promise.catch(() => {})
  return new HostWork((_context, done) => {
    let ended = false
    const finish = (settled: Settled) => {
      if (ended) return
      ended = true
      done(settled)
    }
    promise.then(
      (value) => finish({ ok: true, value }),
      (error) => finish({ ok: false, error }),
    )
    return () => finish({ ok: false, error: new Interrupted() })
  })
}

/** A lazy object of host functions, addressed by path; see `Host.namespace`. */
export class Namespace<R = never> {
  declare readonly requirements?: (_: never) => R
  constructor(
    readonly keys: (path: ReadonlyArray<string>, runId: string) => ReadonlyArray<string>,
    readonly resolve: (path: ReadonlyArray<string>, runId: string) => Fn<R> | DurableFn<R> | HostFailure,
  ) {}
}
