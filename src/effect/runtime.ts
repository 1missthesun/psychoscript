export * as Runtime from "./runtime.js"

import { type Context, Effect } from "effect"
import { adapt } from "./work.js"
import { type DurableFn, type Fn, type Getter, Interrupted, type Namespace } from "../runtime/contract.js"
import type { Diagnostic } from "../runtime/model.js"
import {
  checkMaxBytes,
  compileProgram,
  finishExecution,
  makeProgram,
  type Outcome,
  type Result,
  resumeProgram,
  type Run,
  Script,
  startProgram,
  SuspendError,
  type Suspended,
} from "../runtime/execute.js"
import {
  type CompileOptions,
  type Globals,
  makeSetup,
  type Options,
  type ProgramOptions,
  type SuspendOptions,
} from "../runtime/options.js"
import {
  CellSession,
  type RestoreSessionOptions,
  type SessionBinding,
  type SessionBindingKind,
  type SessionOptions,
  type SessionStore,
  type TrimOptions,
  type TrimResult,
  type UnloadResult,
} from "../runtime/session.js"
import { type Snapshot, SnapshotError } from "../snapshot/snapshot.js"
import { warmupVm } from "../runtime/warmup.js"

export { Script, SuspendError }
export type {
  Outcome,
  RestoreSessionOptions,
  Result,
  Run,
  SessionBinding,
  SessionBindingKind,
  SessionOptions,
  SessionStore,
  Suspended,
  TrimOptions,
  TrimResult,
  UnloadResult,
}
export type {
  CompileOptions,
  GlobalObject,
  Globals,
  Limits,
  Options,
  ProgramOptions,
  SuspendOptions,
  Translate,
} from "../runtime/options.js"

/** A reusable confined runtime over host globals. */
export type Runtime<R = never> = {
  /** Runs a program, from its source or a `Script`, to its end. */
  readonly execute: (code: string | Script, options?: ProgramOptions) => Effect.Effect<Result, never, R>
  /** A program, from its source or a `Script`, ready to run once; nothing runs until `program.run()`. */
  readonly program: (code: string | Script, options?: ProgramOptions) => Program<R>
  /**
   * Parses and compiles a program once into a `Script`, for `program` and `execute` to run many times without doing it
   * again; or the diagnostic a run of it would fail with first (an empty program, a syntax error).
   */
  readonly compile: (
    code: string,
    options?: CompileOptions,
  ) => { readonly ok: true; readonly value: Script } | { readonly ok: false; readonly error: Diagnostic }
  /**
   * A suspended run (its `state`, or that state as bytes) as a program to continue in this runtime, which must be the
   * same build with the same host globals. The state is checked when it runs: `run()` fails with a `SnapshotError`
   * when it can't be resumed here.
   */
  readonly resume: (state: Suspended["state"] | Uint8Array) => Program<R, SnapshotError>
  /** Experimental APIs that may change or be removed without compatibility guarantees. */
  readonly experimental: {
    /** Starts a persistent session whose top-level declarations survive across sequential `eval` calls. */
    readonly session: (options?: SessionOptions) => Session<R>
    /**
     * Restores a saved idle session into this runtime, which must be the same build and provide every host global
     * directly referenced or mutated by the saved state (added or unused removed host globals are allowed).
     * Fails with `SnapshotError` when the state can't be restored here (or lacks a `store` for unloaded bindings).
     */
    readonly restore: (
      state: Snapshot | Uint8Array,
      options?: RestoreSessionOptions,
    ) => Effect.Effect<Session<R>, SnapshotError>
    /**
     * Resumes a session snapshot suspended mid-cell via `session.program(code).suspend()`.
     * Run `program.run()` to finish (or re-suspend) the cell; once it completes, `session` is idle and ready for more cells.
     */
    readonly resume: (
      state: Snapshot | Uint8Array,
      options?: RestoreSessionOptions,
    ) => Effect.Effect<ResumedSession<R>, SnapshotError>
  }
}

/** A restored session with its in-flight suspended cell(s) ready to run once. */
export type ResumedSession<R = never> = {
  readonly session: Session<R>
  /** The first suspended cell's program handle (convenience alias for `programs[0].program`). */
  readonly program: Program<R, SnapshotError>
  /** Every suspended cell's program handle in start order, tagged with its `runId`. */
  readonly programs: ReadonlyArray<{ readonly runId: string; readonly program: Program<R, SnapshotError> }>
}

/** A persistent interpreter session whose cells run in their callers' fibers and may interleave cooperatively at `await`. */
export type Session<R = never> = {
  /** Evaluates code against the session's persistent top-level bindings. */
  readonly eval: (code: string, options?: ProgramOptions) => Effect.Effect<Result, SnapshotError, R>
  /** Returns a one-shot suspendable program that executes one cell against this session's persistent bindings. */
  readonly program: (code: string, options?: ProgramOptions) => Program<R, SnapshotError>
  /** Suspends all currently running cells into one snapshot. Fails with `SuspendError` when idle or blocked. */
  readonly suspend: (options?: SuspendOptions) => Effect.Effect<Suspended, SuspendError>
  /** Unloads cold top-level bindings to the session's `store`, freeing memory. Omit `names` to unload all eligible. */
  readonly unload: (names?: ReadonlyArray<string>) => Effect.Effect<UnloadResult, SuspendError>
  /**
   * Unloads idle groups of bindings to the session's `store`: those unused in the latest `idleCells` cells (default 1)
   * and about `minBytes` encoded bytes or more (default 16 KiB). Cheap when nothing went idle since the last call.
   */
  readonly trim: (options?: TrimOptions) => Effect.Effect<TrimResult, SuspendError>
  /** Saves the idle session to a snapshot. Fails with `SuspendError` while busy or over `options.maxBytes`. */
  readonly save: (options?: SuspendOptions) => Effect.Effect<Snapshot, SuspendError>
  /** Shallow summary of initialized top-level bindings. Never invokes getters, traverses values, or reads `store`. */
  readonly bindings: () => ReadonlyArray<SessionBinding>
}

/**
 * One run of a program. `run()` runs it in the current fiber until it ends or is suspended, and owns its host calls:
 * interrupting `run()` interrupts them. A program runs once: running it again is a defect.
 */
export type Program<R = never, E = never> = {
  /** Runs the program until it ends (a `Result`) or is suspended (a `Suspended` with its state). */
  readonly run: () => Effect.Effect<Outcome, E, R>
  /**
   * Saves the run's state and stops it, at once, from another fiber: `run()` then returns the same `Suspended`, and so
   * does this. It fails with a `SuspendError`, leaving the run running, while a host call that can't be suspended is
   * in progress, or when the state can't be saved or is over `options.maxBytes`. A run that already ended gives its
   * result. Before `run()` starts, this waits for it to start.
   */
  readonly suspend: (options?: SuspendOptions) => Effect.Effect<Outcome, SuspendError>
}

/** The Effect environment the host functions among `G` need, at any depth. */
export type Services<G> = ServicesOf<G, []>

type EffectServices<A> = 0 extends 1 & A ? never : A extends Effect.Effect<infer _A, infer _E, infer R> ? R : never

type ServicesOf<T, Depth extends ReadonlyArray<unknown>> = Depth["length"] extends 8
  ? never
  : T extends Fn<infer R> | DurableFn<infer R> | Getter<infer R> | Namespace<infer R>
    ? R
    : T extends (...args: never) => infer Out
      ? EffectServices<Out> | ServicesOf<T[keyof T], [...Depth, unknown]>
      : T extends object
        ? ServicesOf<T[keyof T], [...Depth, unknown]>
        : never

/**
 * Warms the VM's main loop up, once per process: runs a fixed program that goes through most instructions and kinds of
 * values on a scratch runtime of its own, so the engine compiles the loop for all of them and not only for the first
 * programs a process happens to run. On JavaScriptCore (Bun) a long-lived process that skips it can get 2-4x slower on
 * kinds of programs it runs later. Call it at startup, before the first run, after any `Runtime.make({ engine })`
 * (the engine picks the program). It takes about 35 ms, never touches a runtime or session, never fails, and later
 * runs wait for the first one.
 */
export const warmup: Effect.Effect<void> = Effect.promise(() => warmupVm())

/**
 * Creates a runtime whose programs reach the host globals `options.globals` makes for each run. Throws a `RangeError`
 * for invalid limits.
 */
export const make = <const G extends Globals = {}>(options: Options<G> = {}): Runtime<Services<G>> => {
  type R = Services<G>
  const setup = { ...makeSetup<R>(options), adapt }
  const program = (code: string | Script, programOptions?: ProgramOptions): Program<R> =>
    wrap(
      makeProgram(() =>
        startProgram(setup, code, programOptions?.bindings, programOptions?.runId, programOptions?.typescript),
      ),
    )
  return {
    execute: (code, programOptions) =>
      Effect.flatMap(Effect.context<R>(), (services) =>
        fromPromise((signal) =>
          finishExecution(
            makeProgram(() =>
              startProgram(setup, code, programOptions?.bindings, programOptions?.runId, programOptions?.typescript),
            ).run({
              signal,
              context: services,
            }),
          ),
        ),
      ) as Effect.Effect<Result, never, R>,
    program,
    compile: (code, compileOptions) =>
      compileProgram(code, { typescript: compileOptions?.typescript ?? setup.typescript }),
    resume: (state) => wrap(makeProgram(() => resumeProgram(setup, state))) as Program<R, SnapshotError>,
    experimental: {
      session: (sessionOptions) => wrapSession(CellSession.create(setup, sessionOptions)),
      restore: (state, restoreOptions) =>
        Effect.try({
          try: () => wrapSession<R>(CellSession.restore<R>(setup, state, restoreOptions)),
          catch: (error) => (error instanceof SnapshotError ? error : new SnapshotError(String(error))),
        }),
      resume: (state, restoreOptions) =>
        Effect.try({
          try: () => {
            const resumed = CellSession.resume<R>(setup, state, restoreOptions)
            const programs = resumed.programs.map((item) => ({
              runId: item.runId,
              program: wrap<R>(item.program) as Program<R, SnapshotError>,
            }))
            return {
              session: wrapSession<R>(resumed.session),
              program: programs[0]!.program,
              programs,
            }
          },
          catch: (error) => (error instanceof SnapshotError ? error : new SnapshotError(String(error))),
        }),
    },
  }
}

const wrapSession = <R>(session: CellSession<R>): Session<R> => ({
  eval: (code, programOptions) =>
    Effect.flatMap(Effect.context<R>(), (services: Context.Context<R>) =>
      fromPromise((signal) => session.runCell(code, { ...programOptions, signal, context: services })),
    ) as Effect.Effect<Result, SnapshotError, R>,
  program: (code, programOptions) => wrap<R>(session.cellProgram(code, programOptions)) as Program<R, SnapshotError>,
  suspend: (suspendOptions) => {
    checkMaxBytes(suspendOptions?.maxBytes)
    return fromPromise(() => session.suspend(suspendOptions)) as Effect.Effect<Suspended, SuspendError>
  },
  unload: (names) => fromPromise(() => session.unload(names)) as Effect.Effect<UnloadResult, SuspendError>,
  trim: (trimOptions) => fromPromise(() => session.trim(trimOptions)) as Effect.Effect<TrimResult, SuspendError>,
  save: (suspendOptions) => {
    checkMaxBytes(suspendOptions?.maxBytes)
    return Effect.try({
      try: () => session.save(suspendOptions),
      catch: (error) =>
        error instanceof SuspendError
          ? error
          : new SuspendError({ message: error instanceof Error ? error.message : String(error), running: [] }),
    })
  },
  bindings: () => session.bindings(),
})

// The Effect API over a program's Promise one: `run` gives host calls the caller's services, and interrupting it
// aborts the run.
const wrap = <R>(program: ReturnType<typeof makeProgram<R>>): Program<R, never> => ({
  run: () =>
    Effect.flatMap(Effect.context<R>(), (services: Context.Context<R>) =>
      fromPromise((signal) => program.run({ signal, context: services })),
    ),
  suspend: (options) => {
    const maxBytes = options?.maxBytes
    checkMaxBytes(maxBytes)
    return fromPromise(() => program.suspend(maxBytes)) as Effect.Effect<Outcome, SuspendError>
  },
})

// A Promise as an Effect: `Interrupted` interrupts, a `SuspendError` or `SnapshotError` fails, and anything else is a
// defect. Interrupting the Effect aborts the signal and waits for the Promise to settle.
const fromPromise = <A>(start: (signal: AbortSignal) => Promise<A>): Effect.Effect<A> =>
  Effect.callback<A>((resume) => {
    const controller = new AbortController()
    const settled = start(controller.signal).then(
      (value) => resume(Effect.succeed(value)),
      (error: unknown) =>
        resume(
          error instanceof Interrupted
            ? Effect.interrupt
            : error instanceof SuspendError || error instanceof SnapshotError
              ? (Effect.fail(error) as unknown as Effect.Effect<A>)
              : Effect.die(error),
        ),
    )
    return Effect.promise(() => {
      controller.abort()
      return settled
    })
  })
