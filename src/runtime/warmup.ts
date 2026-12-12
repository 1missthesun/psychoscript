import { parse } from "acorn"
import { currentEngine } from "../engine.js"
import { warmupSource } from "../vm.js"
import { Driver } from "./driver.js"
import { createBuiltins } from "./intrinsics.js"
import { Interpreter } from "./interpreter.js"
import { Source } from "./source.js"

// A cooperative cap on running the warm-up program (parsing and compiling it come first): the driver stops at its next
// slice once this has passed. The program ends in a few milliseconds; past this, something is wrong.
const WARMUP_LIMIT_MS = 2_000

let warming: Promise<void> | undefined

/**
 * Runs `warmupSource` once per process on a scratch interpreter of its own: fresh built-ins, no host globals, session
 * or global object, so nothing a host or session holds is ever touched. It is only a speed hint, so it never fails.
 */
export const warmupVm = (): Promise<void> => (warming ??= run())

const run = async () => {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    const source = warmupSource(currentEngine() !== "v8")
    const ast = parse(source, { ecmaVersion: "latest", sourceType: "script", allowReturnOutsideFunction: true })
    const scratch = new Interpreter<unknown>({ builtins: createBuiltins() })
    scratch.vm.start(new Source("<warmup>", source, ast))
    const driver = new Driver(scratch.vm, undefined)
    // Some hosts have no timers, or throw when one is set outside a request (Cloudflare Workers' global scope).
    if (typeof setTimeout === "function") {
      try {
        timer = setTimeout(() => driver.cancel(), WARMUP_LIMIT_MS)
      } catch {}
    }
    await driver.run()
  } catch {
  } finally {
    try {
      if (timer !== undefined) clearTimeout(timer)
    } catch {}
  }
}
