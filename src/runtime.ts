export * as Runtime from "./runtime.js"

import { Interrupted } from "./runtime/contract.js"
import type { Diagnostic } from "./runtime/model.js"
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
} from "./runtime/execute.js"
import {
  type CompileOptions,
  type Globals,
  makeSetup,
  type Options,
  type ProgramOptions,
  type SuspendOptions,
} from "./runtime/options.js"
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
} from "./runtime/session.js"
import type { Snapshot } from "./snapshot/snapshot.js"
import { warmupVm } from "./runtime/warmup.js"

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
} from "./runtime/options.js"

/** How one run is stopped: aborting `signal` makes it reject with an `AbortError`. */
export type RunOptions = {
  readonly signal?: AbortSignal | undefined
}

/** Options for `Runtime.execute`. */
export type ExecuteOptions = ProgramOptions & RunOptions

/** A reusable confined runtime over host globals. */
export type Runtime = {
  /**
   * Runs a program, from its source or a `Script`, to its end. Rejects with an `AbortError` when `options.signal`
   * aborts.
   */
  readonly execute: (code: string | Script, options?: ExecuteOptions) => Promise<Result>
  /** A program, from its source or a `Script`, ready to run once; nothing runs until `program.run()`. */
  readonly program: (code: string | Script, options?: ProgramOptions) => Program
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
   * same build with the same host globals. The state is checked when it runs: `run()` rejects with a `SnapshotError`
   * when it can't be resumed here.
   */
  readonly resume: (state: Suspended["state"] | Uint8Array) => Program
  /** Experimental APIs that may change or be removed without compatibility guarantees. */
  readonly experimental: {
    /** Starts a persistent session whose top-level declarations survive across sequential `eval` calls. */
    readonly session: (options?: SessionOptions) => Session
    /**
     * Restores a saved idle session into this runtime, which must be the same build and provide every host global
     * directly referenced or mutated by the saved state (added or unused removed host globals are allowed).
     * Throws a `SnapshotError` when the state can't be restored here (or lacks a `store` for unloaded bindings).
     */
    readonly restore: (state: Snapshot | Uint8Array, options?: RestoreSessionOptions) => Session
    /**
     * Resumes a session snapshot that was suspended mid-cell via `session.program(code).suspend()`.
     * Run `program.run()` to finish (or re-suspend) the cell; once it completes, `session` is idle and ready for more cells.
     */
    readonly resume: (state: Snapshot | Uint8Array, options?: RestoreSessionOptions) => ResumedSession
  }
}

/** A restored session with its in-flight suspended cell(s) ready to run once. */
export type ResumedSession = {
  readonly session: Session
  /** The first suspended cell's program handle (convenience alias for `programs[0].program`). */
  readonly program: Program
  /** Every suspended cell's program handle in start order, tagged with its `runId`. */
  readonly programs: ReadonlyArray<{ readonly runId: string; readonly program: Program }>
}

/** A persistent interpreter session. Multiple `eval` / `program` cells may interleave cooperatively at `await`. */
export type Session = {
  /** Evaluates code against the session's persistent top-level bindings. Rejects with `AbortError` on abort. */
  readonly eval: (code: string, options?: ExecuteOptions) => Promise<Result>
  /** Returns a one-shot suspendable program that executes one cell against this session's persistent bindings. */
  readonly program: (code: string, options?: ProgramOptions) => Program
  /** Suspends all currently running cells into one snapshot. Rejects with `SuspendError` when idle or blocked. */
  readonly suspend: (options?: SuspendOptions) => Promise<Suspended>
  /** Unloads cold top-level bindings to the session's `store`, freeing memory. Omit `names` to unload all eligible. */
  readonly unload: (names?: ReadonlyArray<string>) => Promise<UnloadResult>
  /**
   * Unloads idle groups of bindings to the session's `store`: those unused in the latest `idleCells` cells (default 1)
   * and about `minBytes` encoded bytes or more (default 16 KiB). Cheap when nothing went idle since the last call.
   */
  readonly trim: (options?: TrimOptions) => Promise<TrimResult>
  /** Saves the idle session to a snapshot. Throws `SuspendError` while busy or over `options.maxBytes`. */
  readonly save: (options?: SuspendOptions) => Snapshot
  /** Shallow summary of initialized top-level bindings. Never invokes getters, traverses values, or reads `store`. */
  readonly bindings: () => ReadonlyArray<SessionBinding>
}

/**
 * One run of a program. Aborting `run`'s signal stops it and its host calls, and it rejects with an `AbortError`;
 * host work that ignores its call's signal is not waited for. A program runs once: running it again throws.
 */
export type Program = {
  /** Runs the program until it ends (a `Result`) or is suspended (a `Suspended` with its state). */
  readonly run: (options?: RunOptions) => Promise<Outcome>
  /**
   * Saves the run's state and stops it, at once: `run()` then resolves with the same `Suspended`, and so does this. It
   * rejects with a `SuspendError`, leaving the run running, while a host call that can't be suspended is in progress,
   * or when the state can't be saved or is over `options.maxBytes`. A run that already ended gives its result. Before
   * `run()` starts, this waits for it to start.
   */
  readonly suspend: (options?: SuspendOptions) => Promise<Outcome>
}

/**
 * Warms the VM's main loop up, once per process: runs a fixed program that goes through most instructions and kinds of
 * values on a scratch runtime of its own, so the engine compiles the loop for all of them and not only for the first
 * programs a process happens to run. On JavaScriptCore (Bun) a long-lived process that skips it can get 2-4x slower on
 * kinds of programs it runs later. Call it at startup, before the first run, after any `Runtime.make({ engine })`
 * (the engine picks the program). It takes about 35 ms, never touches a runtime or session, never fails, and later
 * calls return the first call's promise.
 */
export const warmup = (): Promise<void> => warmupVm()

/**
 * Creates a runtime whose programs reach the host globals `options.globals` makes for each run. Throws a `RangeError`
 * for invalid limits.
 */
export const make = <const G extends Globals = {}>(options: Options<G> = {}): Runtime => {
  const setup = makeSetup<never>(options)
  const start = (code: string | Script, programOptions?: ProgramOptions) =>
    makeProgram(() =>
      startProgram(setup, code, programOptions?.bindings, programOptions?.runId, programOptions?.typescript),
    )
  return {
    execute: (code, executeOptions) =>
      aborting(finishExecution(start(code, executeOptions).run({ signal: executeOptions?.signal })), executeOptions?.signal),
    program: (code, programOptions) => wrap(start(code, programOptions)),
    compile: (code, compileOptions) =>
      compileProgram(code, { typescript: compileOptions?.typescript ?? setup.typescript }),
    resume: (state) => wrap(makeProgram(() => resumeProgram(setup, state))),
    experimental: {
      session: (sessionOptions) => wrapSession(CellSession.create(setup, sessionOptions)),
      restore: (state, restoreOptions) => wrapSession(CellSession.restore(setup, state, restoreOptions)),
      resume: (state, restoreOptions) => {
        const resumed = CellSession.resume(setup, state, restoreOptions)
        const programs = resumed.programs.map((item) => ({ runId: item.runId, program: wrap(item.program) }))
        return { session: wrapSession(resumed.session), program: programs[0]!.program, programs }
      },
    },
  }
}

const wrapSession = (session: CellSession<never>): Session => ({
  eval: (code, executeOptions) => aborting(session.runCell(code, executeOptions), executeOptions?.signal),
  program: (code, programOptions) => wrap(session.cellProgram(code, programOptions)),
  suspend: async (suspendOptions) => {
    checkMaxBytes(suspendOptions?.maxBytes)
    return session.suspend(suspendOptions)
  },
  unload: (names) => session.unload(names),
  trim: (trimOptions) => session.trim(trimOptions),
  save: (suspendOptions) => session.save(suspendOptions),
  bindings: () => session.bindings(),
})

const wrap = (program: ReturnType<typeof makeProgram<never>>): Program => ({
  run: (runOptions) => aborting(program.run({ signal: runOptions?.signal }), runOptions?.signal),
  suspend: async (suspendOptions) => {
    checkMaxBytes(suspendOptions?.maxBytes)
    return program.suspend(suspendOptions?.maxBytes)
  },
})

// An aborted run rejects with a DOMException named "AbortError", as `fetch` does; its cause is the signal's reason.
const aborting = <A>(promise: Promise<A>, signal: AbortSignal | undefined): Promise<A> =>
  promise.catch((error: unknown) => {
    if (!(error instanceof Interrupted)) throw error
    const abort = new DOMException("The run was aborted.", "AbortError")
    if (signal?.reason !== undefined) Object.defineProperty(abort, "cause", { value: signal.reason, configurable: true })
    throw abort
  })
