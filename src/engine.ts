/**
 * The JavaScript engine running psychoscript, as a speed hint: it picks the program the VM warms its main loop with,
 * once per process, and nothing else. Never base a security decision on it.
 */
export type Engine = "jsc" | "v8" | "spidermonkey"

export const engines: ReadonlyArray<Engine> = ["jsc", "v8", "spidermonkey"]

let preferred: Engine | undefined

/** Records the host's `engine` option; the first one given wins. */
export const preferEngine = (engine: Engine): void => {
  preferred ??= engine
}

declare const Deno: unknown

/** The host's `engine` option, or the engine the host suggests, or undefined when nothing does. */
export const currentEngine = (): Engine | undefined => preferred ?? hostEngine() ?? stackEngine()

// Every global is read through `typeof`, so this runs in a browser too.
const hostEngine = (): Engine | undefined => {
  if (typeof Bun !== "undefined") return "jsc"
  if (typeof Deno !== "undefined") return "v8"
  if (typeof process !== "undefined" && typeof process.versions?.v8 === "string") return "v8"
  return undefined
}

/**
 * The engine `Error.stack`'s layout suggests, for hosts without a global that names one (browsers): `stack` is
 * non-standard, so V8 (Chrome, Node >= 21) makes it an accessor on each error, JavaScriptCore (Safari, Bun) a data
 * property on each error, SpiderMonkey (Firefox) an accessor on Error.prototype. A page may patch it; this is only a hint.
 */
export const stackEngine = (): Engine | undefined => {
  if (typeof Object.getOwnPropertyDescriptor(Error.prototype, "stack")?.get === "function") return "spidermonkey"
  const own = Object.getOwnPropertyDescriptor(new Error(), "stack")
  if (typeof own?.get === "function") return "v8"
  if (own !== undefined && "value" in own) return "jsc"
  return undefined
}
