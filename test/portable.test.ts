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

  test("a long loop completes without setImmediate, MessageChannel, setTimeout, or clearTimeout", async () => {
    const host = globalThis as {
      setImmediate?: unknown
      MessageChannel?: unknown
      setTimeout?: unknown
      clearTimeout?: unknown
    }
    const saved = {
      setImmediate: host.setImmediate,
      MessageChannel: host.MessageChannel,
      setTimeout: host.setTimeout,
      clearTimeout: host.clearTimeout,
    }
    try {
      delete host.setImmediate
      delete host.MessageChannel
      delete host.setTimeout
      delete host.clearTimeout
      const result = await Runtime.make().execute("let s = 0; for (let i = 0; i < 300000; i++) s += i; return s")
      expect(result.ok ? result.value : result.error).toBe(44999850000)
    } finally {
      host.setImmediate = saved.setImmediate
      host.MessageChannel = saved.MessageChannel
      host.setTimeout = saved.setTimeout
      host.clearTimeout = saved.clearTimeout
    }
  })

  test("a long loop completes when setTimeout throws synchronously and setImmediate/MessageChannel are absent", async () => {
    const host = globalThis as { setImmediate?: unknown; MessageChannel?: unknown; setTimeout?: unknown }
    const saved = {
      setImmediate: host.setImmediate,
      MessageChannel: host.MessageChannel,
      setTimeout: host.setTimeout,
    }
    let calls = 0
    try {
      delete host.setImmediate
      delete host.MessageChannel
      host.setTimeout = () => {
        calls++
        throw new Error("timers disabled")
      }
      const result = await Runtime.make().execute("let s = 0; for (let i = 0; i < 300000; i++) s += i; return s")
      expect(result.ok ? result.value : result.error).toBe(44999850000)
      expect(calls).toBeGreaterThan(0)
    } finally {
      host.setImmediate = saved.setImmediate
      host.MessageChannel = saved.MessageChannel
      host.setTimeout = saved.setTimeout
    }
  })

  test("a short program completes without clearTimeout", async () => {
    const host = globalThis as { clearTimeout?: unknown }
    const saved = host.clearTimeout
    try {
      delete host.clearTimeout
      const result = await Runtime.make().execute("return 1 + 1")
      expect(result.ok ? result.value : result.error).toBe(2)
    } finally {
      host.clearTimeout = saved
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
