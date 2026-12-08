import { describe, expect, test } from "bun:test"
import { Host, Runtime } from "../src/index.js"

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

  test("ungranted std:* module says this runtime doesn't provide it", async () => {
    const runtime = Runtime.make({ globals: () => ({ fs: { promises: {} } }) })
    const cases = [
      [`import fs from "std:fs"; return fs`, "std:fs"],
      [`import { fetch } from "std:fetch"; return fetch`, "std:fetch"],
      [`import * as c from "std:crypto"; return c`, "std:crypto"],
      [`import "std:fs"`, "std:fs"],
      [`return require("std:env")`, "std:env"],
      [`return require("std:fs/promises")`, "std:fs/promises"],
      [`return await import("std:fs")`, "std:fs"],
    ] as const
    for (const [code, specifier] of cases) {
      const result = await runtime.execute(code)
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.error.message).toStartWith(`Error: Cannot import "${specifier}": this runtime doesn't provide it.`)
      }
    }
  })

  test("empty std: suffix and bare package names still say packages can't be installed", async () => {
    const runtime = Runtime.make({ globals: () => ({}) })
    const cases = [
      [`return require("std:")`, "std:"],
      [`return require("std")`, "std"],
      [`return require("lodash")`, "lodash"],
    ] as const
    for (const [code, specifier] of cases) {
      const result = await runtime.execute(code)
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.error.message).toStartWith(`Error: Cannot import "${specifier}": packages can't be installed here.`)
      }
    }
  })

  test("granted std:* module loads its host global every way", async () => {
    const runtime = Runtime.make({
      modules: { "std:fs": "fs", "std:fetch": "fetch" },
      globals: () => ({
        fs: {
          tag: "fs",
          read: Host.fn(([path]) => `read ${String(path)}`),
        },
        fetch: Host.fn(([url]) => `fetched ${String(url)}`),
      }),
    })
    const result = await runtime.execute(`
      import fs from "std:fs"
      import { read } from "std:fs"
      import * as fsNs from "std:fs"
      const required = require("std:fs")
      const fetched = (await import("std:fetch")).default
      return [fs.tag, read("a"), fsNs.read("b"), required === fs, fsNs.default === fs, fetched("c")]
    `)
    expect(result.ok).toBe(true)
    if (result.ok) expect(result.value).toEqual(["fs", "read a", "read b", true, true, "fetched c"])
  })

  test("mapped std:* module without its global still says this runtime doesn't provide it", async () => {
    const runtime = Runtime.make({ modules: { "std:fs": "fs" }, globals: () => ({}) })
    for (const code of [`import fs from "std:fs"; return fs`, `return require("std:fs")`]) {
      const result = await runtime.execute(code)
      expect(result.ok).toBe(false)
      if (!result.ok) {
        expect(result.error.message).toStartWith(`Error: Cannot import "std:fs": this runtime doesn't provide it.`)
      }
    }
  })
})
