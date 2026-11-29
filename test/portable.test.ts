import { describe, expect, test } from "bun:test"
import { Runtime } from "../src/index.js"

// psychoscript runs on Node, Bun and browsers alike: nothing here may depend on the host being one of them.

describe("portable", () => {
  test("a run yields between slices without setImmediate, and without MessageChannel", async () => {
    const host = globalThis as { setImmediate?: unknown; MessageChannel?: unknown }
    const saved = { setImmediate: host.setImmediate, MessageChannel: host.MessageChannel }
    const sliced = async () => {
      const result = await Runtime.make({ limits: { timeoutMs: 50 } }).execute("while (true) {}")
      expect(result.ok ? undefined : result.error.kind).toBe("TimeoutExceeded")
    }
    try {
      delete host.setImmediate
      await sliced()
      delete host.MessageChannel
      await sliced()
    } finally {
      host.setImmediate = saved.setImmediate
      host.MessageChannel = saved.MessageChannel
    }
  })

  test("a program reaches no page, Node or Bun globals, and no way to make code", async () => {
    const names = ["window", "document", "self", "globalThis", "fetch", "localStorage", "XMLHttpRequest", "process",
      "Bun", "Deno", "global", "eval", "setTimeout"]
    const result = await Runtime.make().execute(`
      const made = [() => ({}).constructor.constructor("return 1")(), () => (async () => {}).constructor("return 1")()]
      return [${names.map((name) => `typeof ${name}`).join(", ")}, ...made.map((make) => { try { make() } catch (error) { return error.name } })]`)
    expect(result.ok ? result.value : result.error).toEqual([...names.map(() => "undefined"), "TypeError", "TypeError"])
  })
})
