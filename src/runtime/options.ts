import type { Json } from "../data.js"
import { type Engine, engines, preferEngine } from "../engine.js"
import type { Run, Setup } from "./execute.js"
import { globalNames } from "./globals.js"
import type { Interpreter } from "./interpreter.js"
import { MAX_VALUE_DEPTH_LIMIT } from "./limits.js"

/** Budgets enforced on each run. Time counts active time only, across every resume of a run. */
export type Limits = {
  /** Wall-clock milliseconds before interruption. No default: absent means no timeout. */
  readonly timeoutMs?: number
  /**
   * Maximum UTF-8 bytes retained from the result and logs. Warnings have a separate equal budget; truncation notices
   * are additional.
   */
  readonly maxOutputBytes?: number
  /**
   * The deepest nesting a value may have where it crosses between the program and the host: the result, a host call's
   * arguments and what it returns. `JSON.stringify` copies to the same depth. 256 by default; from 1 to 256, as the
   * copies recurse once a level. A value nested deeper fails with a `TypeError` (a `RangeError` for the result and
   * `JSON.stringify`).
   */
  readonly maxValueDepth?: number
}

/**
 * How values cross between the program and host functions. The run's result only takes `functions: "mark"`.
 */
export type Translate = {
  /**
   * A program function inside an argument: `"error"` (the default) fails the call; `"drop"` leaves it out, as
   * `JSON.stringify` does: an object's key is left out, an array's item is `null`, and an argument is `undefined`;
   * `"mark"` puts `Host.functionMarker` in its place, and in the run's result where a function would be left out;
   * `"source"` puts the text `fn.toString()` gives in its place (a host namespace's function is left out, and the
   * run's result leaves functions out).
   */
  readonly functions?: "error" | "drop" | "mark" | "source" | undefined
  /**
   * A program promise inside an argument: `"error"` (the default) fails the call; `"await"` makes the call wait for it
   * to settle and use its value. A rejection fails the call with its reason.
   */
  readonly promises?: "error" | "await" | undefined
  /** Copy ArrayBuffers in both directions as Uint8Arrays (the default) or preserve their type. */
  readonly arrayBuffers?: "bytes" | "preserve" | undefined
}

/** A runtime's global object; see `Options.globalObject`. */
export type GlobalObject = {
  /** The name it is bound to, such as `"globalThis"`: an identifier no built-in or host global has. */
  readonly name: string
  /** What it holds when it is made, as JSON data. */
  readonly properties?: Readonly<Record<string, Json>> | undefined
  /**
   * What assigning a name nothing declares, and the global object doesn't have, does: `"throw"` (the default) fails with
   * `Unknown identifier`, as without a global object; `"create"` adds it to the global object.
   */
  readonly undeclaredAssignment?: "throw" | "create" | undefined
}

/** A runtime's host globals for one run: `Host.fn`, `Host.durableFn`, `Host.namespace`, and plain values of them. */
export type Globals = Readonly<Record<string, unknown>>

/** How `Runtime.make` sets up a runtime: its host globals, module aliases, limits, and argument translation. */
export type Options<G extends Globals = Globals> = {
  /**
   * The globals a program reaches, made for each run when it starts and again when it resumes, so they can keep the
   * run's own state in `run.metadata`.
   */
  readonly globals?: ((run: Run) => G) | undefined
  /** Module names that load a global, beyond its own name: `{ bun: "Bun" }` makes `import "bun"` load `Bun`. */
  readonly modules?: Readonly<Record<string, string>> | undefined
  /** Budgets every run gets; none by default. */
  readonly limits?: Limits | undefined
  /** How functions, promises and ArrayBuffers cross the host boundary. */
  readonly translate?: Translate | undefined
  /**
   * The JavaScript engine running psychoscript: `"jsc"` (Bun, Safari), `"v8"` (Node, Chrome) or `"spidermonkey"`
   * (Firefox). Only a speed hint: it picks the program `Runtime.warmup()` runs, so the first runtime made with it
   * decides. Without one: `"jsc"` on Bun, `"v8"` on Node and Deno, and elsewhere a
   * guess from `Error.stack`'s layout.
   */
  readonly engine?: Engine | undefined
  /**
   * Whether a run may start from the built-ins an earlier run used, of this runtime or any other in the process that
   * reuses them, instead of making them again (most of a short run's cost). Only built-ins no program changed are handed
   * on, and only by a run that returned or failed with no host work left running; the next run sees nothing of the
   * earlier one. `false` makes them for every run. Default `true`.
   */
  readonly reuse?: boolean | undefined
  /**
   * An ordinary object bound to `globalObject.name`, as `globalThis` is in JavaScript; none by default. A name no scope
   * declares and no host global, built-in or session binding has is looked up among its own data properties, for a read,
   * `typeof` or an assignment. A run makes it when it starts, and saves it with its state. A session makes it once, as a
   * `const` binding saved with the session that no cell may declare again; a restored session that already has a binding
   * of that name takes it as the global object when it holds a plain object, and fails otherwise.
   */
  readonly globalObject?: GlobalObject | undefined
  /**
   * Whether programs and sessions default to erasable TypeScript mode (see `CompileOptions.typescript`).
   * Individual `compile`, `execute`, `program`, `session`, and `session.eval` calls can override this default.
   * Defaults to `false` (plain JavaScript).
   */
  readonly typescript?: boolean | undefined
}

/** Options for compiling or parsing a source. */
export type CompileOptions = {
  /**
   * Parse the source as TypeScript and erase type-only syntax (annotations, `interface`, `type`, `as`, `satisfies`,
   * `!`, generics, `import type`/`export type`, `declare`, and class member modifiers). Non-erasable syntax
   * (`enum`, `namespace` with values, parameter properties, decorators, `import x = require`) fails with
   * `UnsupportedSyntax`. Defaults to `false` (plain JavaScript).
   */
  readonly typescript?: boolean | undefined
}

/** Options for `Runtime.program`. */
export type ProgramOptions = CompileOptions & {
  /** Read-only JSON values bound in the program's outer scope (shadowable by top-level declarations). */
  readonly bindings?: Readonly<Record<string, Json>> | undefined
  /** Names this run's host calls (`<runId>:<callId>`); a random UUID by default. */
  readonly runId?: string | undefined
}

/** How `program.suspend` saves a run's state. */
export type SuspendOptions = {
  /** The most bytes a saved state may take; a larger one fails the suspend, and the run goes on. */
  readonly maxBytes?: number
}

// Built-ins depend on no runtime's options (a run binds its own when it starts), so every runtime that reuses them shares
// one list of idle ones.
const idle: Array<Interpreter<unknown>> = []

/** A runtime's setup from its options. Throws a `RangeError` for invalid limits or an unknown engine. */
export const makeSetup = <R>(options: Options<Globals>): Setup<R> => {
  const setup: Setup<R> = {
    limits: {
      timeoutMs: validateLimit("timeoutMs", options.limits?.timeoutMs, 1),
      maxOutputBytes: validateLimit("maxOutputBytes", options.limits?.maxOutputBytes, 0),
      maxValueDepth: validateLimit("maxValueDepth", options.limits?.maxValueDepth, 1, MAX_VALUE_DEPTH_LIMIT),
    },
    globals: options.globals,
    modules: options.modules,
    translate: {
      functions: options.translate?.functions ?? "error",
      promises: options.translate?.promises ?? "error",
      arrayBuffers: options.translate?.arrayBuffers ?? "bytes",
    },
    idle: options.reuse === false ? undefined : idle,
    globalObject: validateGlobalObject(options.globalObject),
    typescript: options.typescript === true,
  }
  if (options.engine !== undefined) {
    if (!engines.includes(options.engine)) throw new RangeError(`engine must be one of ${engines.join(", ")}.`)
    preferEngine(options.engine)
  }
  return setup
}

/** What makes `name` unusable as `globalObject.name`, as "globalObject.name …", or undefined when it's fine. */
export const globalObjectNameProblem = (name: unknown): string | undefined => {
  if (typeof name !== "string" || !/^[A-Za-z_$][\w$]*$/.test(name)) return "globalObject.name must be an identifier."
  if (globalNames.has(name)) return `globalObject.name '${name}' is a built-in global.`
  return undefined
}

const validateGlobalObject = (option: GlobalObject | undefined): Setup<unknown>["globalObject"] => {
  if (option === undefined) return undefined
  const problem = globalObjectNameProblem(option.name)
  if (problem !== undefined) throw new RangeError(problem)
  const assignment = option.undeclaredAssignment ?? "throw"
  if (assignment !== "throw" && assignment !== "create") {
    throw new RangeError('globalObject.undeclaredAssignment must be "throw" or "create".')
  }
  return { name: option.name, properties: option.properties ?? {}, create: assignment === "create" }
}

const validateLimit = (name: string, value: number | undefined, minimum: number, maximum?: number): number | undefined => {
  if (value === undefined) return value
  if (maximum !== undefined && (!Number.isSafeInteger(value) || value < minimum || value > maximum)) {
    throw new RangeError(`${name} must be an integer from ${minimum} to ${maximum}.`)
  }
  if (!Number.isSafeInteger(value) || value < minimum) {
    throw new RangeError(`${name} must be a safe integer greater than or equal to ${minimum}.`)
  }
  return value
}
