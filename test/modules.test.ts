import { describe, expect, test } from "bun:test"
import { Runtime } from "../src/index.js"

const names = ["constructor", "valueOf", "toString", "hasOwnProperty", "__proto__"]

describe("modules", () => {
  test("require of an Object.prototype key fails like any unknown module", async () => {
    const runtime = Runtime.make({ globals: () => ({}) })
    for (const name of names) {
      const result = await runtime.execute(`const m = require(${JSON.stringify(name)}); return [typeof m, String(m)]`)
      expect(result.ok).toBe(false)
      if (!result.ok) expect(result.error.message).toContain(`Cannot import "${name}"`)
    }
  })

  test("import of an Object.prototype key fails like any unknown module", async () => {
    const runtime = Runtime.make({ globals: () => ({}) })
    for (const name of names) {
      const result = await runtime.execute(`import * as m from ${JSON.stringify(name)}\nreturn typeof m`)
      expect(result.ok).toBe(false)
      if (!result.ok) expect(result.error.message).toContain(`Cannot import "${name}"`)
    }
  })
})
