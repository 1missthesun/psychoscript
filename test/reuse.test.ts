import { beforeEach, describe, expect, test } from "bun:test"
import { Host } from "../src/host-function.js"
import { Runtime } from "../src/runtime.js"
import { compileProgram, finishExecution, makeProgram, resumeProgram, type Setup, startProgram } from "../src/runtime/execute.js"
import { Interpreter } from "../src/runtime/interpreter.js"
import { createBuiltins } from "../src/runtime/intrinsics.js"
import { Arr, Fn, Native, Obj } from "../src/runtime/objects.js"
import { makeSetup, type Options } from "../src/runtime/options.js"
import { Vm } from "../src/vm.js"
import { digestDifference, realmDigest } from "./realm-digest.js"

// A run hands its built-ins to the next run, of any runtime in the process, when the run left them as made. These
// tests run an attack (A) and then a probe (B): B must answer exactly as it does in a runtime of its own, whether A's
// built-ins were handed on (A changed nothing they hold) or dropped (A changed them, or A's run can't hand them on).
// Every runtime of the suite shares the process's idle list, so every test runs on built-ins earlier tests left clean.

// The process's idle runtimes. Each test here starts with none, so it knows which one a run hands on.
const idle = makeSetup({}).idle!
beforeEach(() => {
  idle.length = 0
})

const later = Promise.withResolvers<void>()
const globals = () => ({
  api: { items: [1, 2, 3], nested: { name: "api" } },
  echo: Host.fn(([value]) => value),
  argKeys: Host.fn(([value]) => Object.keys(value as object)),
  key: Host.fn((_, call) => call.key.slice(call.key.lastIndexOf(":"))),
  slow: Host.fn(async () => {
    await later.promise
    return 1
  }, { type: "async" }),
  tools: Host.namespace({
    keys: () => ["ping"],
    resolve: (path) => (path.join(".") === "ping" ? Host.fn(() => "pong") : Host.missing("none")),
  }),
})

const runtime = (options: Options = {}) => {
  const setup: Setup<never> = makeSetup({ globals, limits: { timeoutMs: 2000 }, ...options })
  const run = (code: string, bindings?: Record<string, string>) => finishExecution(startProgram(setup, code, bindings).run())
  return { setup, run, idle: () => (setup.idle === undefined ? [] : idle) }
}

const fresh = realmDigest(new Interpreter({ builtins: createBuiltins() }))

// Everything a program could read that an earlier run might have left behind.
const probe = `
const out = {}
const names = (o) => Object.getOwnPropertyNames(o).sort().join(",")
out.objectProto = names(Object.prototype)
out.arrayProto = names(Array.prototype) + ":" + Array.prototype.length
out.prototypes = [String.prototype, Number.prototype, Boolean.prototype, Function.prototype, Error.prototype, Date.prototype, Promise.prototype, Map.prototype, RegExp.prototype].map(names)
out.plain = [({}).polluted, [].polluted, "".polluted, (1).polluted, true.polluted, (() => 1).polluted]
out.statics = [names(JSON), names(Math), names(Object), names(Array), names(Error), names(Symbol), names(Promise), names(RegExp)]
out.extensible = [Object.isExtensible(Object.prototype), Object.isFrozen(Array.prototype), Object.isSealed(Math), Object.isExtensible(JSON)]
out.methods = [typeof [].map, typeof Object.prototype.toString, [].map.foo, Math.max.cache, Math.max(1, 2), JSON.parse("[1]").length]
out.calls = [[1, 2, 3].map((x) => x * 2).join(), (function () { return this }).call(5), String(Object.prototype.toString.call([]))]
out.iterate = [...[1, 2], ...new Set([3]), ...new Map([[4, 5]]).keys()]
function* g() { yield 1 }
out.generator = [names(Object.getPrototypeOf(g)), names(Object.getPrototypeOf(g())), [...g()]]
out.errors = [new Error("e").name, new TypeError("t").message, String(new RangeError("r"))]
out.globals = [typeof leakedVar, typeof leakedFn, typeof leakedLet, typeof leakedConst, typeof secret, typeof globalThis, typeof Reflect]
out.symbols = [typeof Symbol.for, typeof Symbol.keyFor, names(Symbol)]
out.regexp = [/a/g.lastIndex, /a/g.exec("aaa").index, RegExp.$1, RegExp.lastMatch, typeof RegExp.input]
out.modules = [require("util").leak, require("url").leak, require("buffer").leak]
import * as util from "util"
out.namespace = [util.leak, names(util)]
out.host = [api.leak, api.items.length, api.nested.leak, names(api), tools.leak]
out.keys = [key(), key()]
out.async = await Promise.all([echo(1), Promise.resolve(2)])
console.log("probe")
console.count("a")
console.timeEnd("t")
console.group()
console.log("indented?")
return out
`

const expected = await runtime({ reuse: false }).run(probe)
test("the probe runs", () => {
  expect(expected).toMatchObject({ ok: true, logs: ["probe", "a: 1", "[warn] No such label 't' for console.timeEnd()", "  indented?"] })
})

type Pair = { readonly ok: boolean; readonly handedOn: boolean }

/** Runs `attack` and then the probe on one runtime, and checks the probe. Returns whether A's built-ins were handed on. */
const pair = async (attack: string, options: { readonly bindings?: Record<string, string> } = {}): Promise<Pair> => {
  const rt = runtime()
  await rt.run("return 1")
  const before = rt.idle()[0]!
  expect(before).toBeInstanceOf(Interpreter)
  const result = await rt.run(attack, options.bindings)
  const handedOn = rt.idle()[0] === before
  if (handedOn) expect(digestDifference(fresh, realmDigest(before))).toBeUndefined()
  expect(await rt.run(probe)).toEqual(expected)
  return { ok: result.ok, handedOn }
}

describe("a run's built-ins are handed on only when it changed none of them", () => {
  const changes: Record<string, string> = {
    "Object.prototype": "Object.prototype.polluted = 1",
    "a prototype reached through getPrototypeOf": "Object.getPrototypeOf({}).polluted = 1; Object.getPrototypeOf(Object.getPrototypeOf([])).other = 2",
    "a prototype reached through an instance's constructor": "[].constructor.prototype.polluted = 1",
    "Array.prototype": "Array.prototype.polluted = 1",
    "Array.prototype element": "Array.prototype[0] = 1",
    "Array.prototype push": "Array.prototype.push(1, 2)",
    "Array.prototype length": "Array.prototype.length = 3",
    "Array.prototype sort on itself": "Array.prototype.sort.call(Array.prototype); Array.prototype.reverse.call(Array.prototype)",
    "primitive prototypes": "String.prototype.polluted = 1; Number.prototype.polluted = 1; Boolean.prototype.polluted = 1",
    "a function's prototype": "Function.prototype.polluted = 1",
    "defineProperty": "Object.defineProperty(JSON, 'parse', { value: () => [] })",
    "defineProperties": "Object.defineProperties(Math, { max: { value: () => 0 } })",
    "assign": "Object.assign(Math, { max: () => 0 })",
    "an accessor": "Object.defineProperty(Object.prototype, 'polluted', { get() { return 1 }, configurable: true })",
    "a setter": "Object.defineProperty(Array.prototype, 'polluted', { set(v) {}, configurable: true })",
    "freeze": "Object.freeze(Object.prototype)",
    "seal": "Object.seal(Array.prototype)",
    "preventExtensions": "Object.preventExtensions(Math)",
    "delete": "delete Array.prototype.map; delete Object.prototype.toString",
    "Function.prototype.call": "Function.prototype.call = () => 1",
    "Promise.prototype.then": "Promise.prototype.then = function () { return 1 }",
    "the array iterator": "Array.prototype[Symbol.iterator] = function* () { yield 9 }",
    "the iterator's next": "Object.getPrototypeOf([][Symbol.iterator]()).next = () => ({ done: true })",
    "Error.prototype": "Error.prototype.name = 'Hacked'; Error.stackTraceLimit = 0",
    "Date.prototype": "Date.prototype.toJSON = () => 'x'",
    "Map.prototype.set": "Map.prototype.set = () => 1",
    "constructor": "Object.prototype.constructor = null",
    "generator prototypes": "Object.getPrototypeOf(function* () {}).prototype.polluted = 1; Object.getPrototypeOf((function* () {})()).polluted = 1",
    "a method's own property": "[].map.foo = 1",
    "a native's own property": "Math.max.cache = {}",
    "a statics": "Object.polluted = 1; Array.from = () => []",
    "RegExp.prototype": "RegExp.prototype.exec = () => null",
    "a class field through a constructor's return": "class B { constructor() { return Array.prototype } } class C extends B { polluted = 1 }; new C()",
    "a required module": "require('crypto').leak = 1",
    "a module's member": "require('buffer').Buffer.leak = 1",
  }
  for (const [name, attack] of Object.entries(changes)) {
    test(name, async () => {
      // The attack itself succeeds: its built-ins are dropped because it changed them, not because it failed.
      expect(await pair(attack)).toEqual({ ok: true, handedOn: false })
    })
  }
})

describe("a run's own state never reaches the next run", () => {
  const leaks: Record<string, readonly [attack: string, bindings?: Record<string, string>]> = {
    "top-level declarations": ["var leakedVar = 1; function leakedFn() {} let leakedLet = 1; const leakedConst = 1; return 1"],
    "a global assignment": ["try { Math = 1 } catch {} try { undeclared = 1 } catch {} return 1"],
    "bindings": ["return secret", { secret: "s" }],
    "console state": ['console.count("a"); console.count("a"); console.time("t"); console.group(); console.group(); console.log("secret"); return 1'],
    "a required module object": ["require('util').leak = 1; require('url').leak = 1; require('buffer').leak = 1; return 1"],
    "an import namespace": ["import * as util from 'util'; util.leak = 1; return 1"],
    "host globals": ["api.leak = 1; api.items.push(4); api.nested.leak = 1; try { tools.leak = 1 } catch {} return 1"],
    "host call ids": ["key(); key(); key(); return 1"],
    "a WeakMap keyed on built-ins": ["const w = new WeakMap(); w.set(Object.prototype, 1); w.set(Array.prototype, 2); new WeakSet().add(Math); return 1"],
    "a RegExp's lastIndex": ["const r = /a/g; r.exec('aaa'); r.exec('aaa'); return r.lastIndex"],
    "symbol keys": ["const o = { [Symbol.iterator]: 1 }; try { Symbol.for('k') } catch {} return typeof Symbol.for"],
    "a promise left pending": ["new Promise(() => {}); Promise.resolve().then(() => 1); return 1"],
    "a JSON __proto__ key": ["const o = JSON.parse('{\"__proto__\": {\"polluted\": 1}}'); return Object.keys(o).length"],
    "freezing its own objects": ["const o = Object.freeze({ a: [] }); Object.seal([]); return 1"],
  }
  for (const [name, [attack, bindings]] of Object.entries(leaks)) {
    test(name, async () => {
      expect(await pair(attack, { bindings })).toEqual({ ok: true, handedOn: true })
    })
  }
})

test("a run of native callback loops (sort, map, filter, groupBy...) hands on its built-ins, untouched", async () => {
  const attack = "const rows = Array.from({ length: 50 }, (_, i) => ({ i, k: (i * 7) % 11 })); const sorted = rows.toSorted((a, b) => a.k - b.k || a.i - b.i); rows.sort((a, b) => b.i - a.i); const m = sorted.map((r) => r.i).filter((i) => i % 2).flatMap((i) => [i, i]); const g = Object.groupBy(rows, (r) => r.k % 3); new Map([[1, 2]]).forEach((v) => v); return [m.reduce((a, b) => a + b, 0), m.some((x) => x > 40), m.every((x) => x >= 0), m.find((x) => x > 10), m.findLast((x) => x < 10), Object.keys(g).length, Array.from('abc', (c) => c.toUpperCase()).join('')]"
  // In round-trip mode the loops' slices restore the run into a new runtime, which is never handed on.
  expect(await pair(attack)).toEqual({ ok: true, handedOn: process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1" })
})

describe("runtimes share the process's built-ins, and nothing else", () => {
  // Runtimes made with other limits, host globals, translate options and module names than the one whose run handed the
  // built-ins on. Each still has the probe's host globals.
  const others: Record<string, Options> = {
    "other limits": { limits: { timeoutMs: 5000, maxValueDepth: 16, maxOutputBytes: 1_000_000 } },
    "other host globals": { globals: () => ({ ...globals(), bOnly: "b" }) },
    "other translate options": { translate: { functions: "drop", promises: "await" } },
    "other module names": { modules: { mine: "api" } },
  }
  const attacks: Record<string, readonly [attack: string, handedOn: boolean]> = {
    "a change to a built-in": ["Object.prototype.polluted = 1; Array.prototype.push(1); Math.max.cache = {}; return 1", false],
    "freezing a built-in": ["Object.freeze(Object.prototype); return 1", false],
    "a required module": ["require('crypto').leak = 1; return 1", false],
    "the run's own state": ["var leakedVar = 1; function leakedFn() {} api.leak = 1; key(); console.count('a'); return 1", true],
  }
  for (const [other, options] of Object.entries(others))
    for (const [name, [attack, handedOn]] of Object.entries(attacks))
      test(`${name}, then a runtime with ${other}`, async () => {
        const a = runtime({ globals: () => ({ ...globals(), aOnly: "a" }) })
        const b = runtime(options)
        await a.run("return 1")
        const before = idle[0]!
        expect(await a.run(attack)).toMatchObject({ ok: true })
        expect(idle[0] === before).toBe(handedOn)
        if (handedOn) expect(digestDifference(fresh, realmDigest(before))).toBeUndefined()
        expect(await b.run(probe)).toEqual(expected)
        // The other runtime's run started from them and handed them on again (in round-trip mode its host calls
        // continue it in a restored runtime, which is never handed on).
        if (handedOn && process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1") expect(idle.length === 1 && idle[0] === before).toBe(true)
        expect(await b.run("return [typeof aOnly, typeof bOnly]")).toMatchObject({
          ok: true,
          value: ["undefined", other === "other host globals" ? "string" : "undefined"],
        })
        expect(await a.run(probe)).toEqual(expected)
      })

  test("a run binds its own runtime's options to built-ins another runtime's run handed on", async () => {
    const a = runtime({ limits: { timeoutMs: 2000, maxValueDepth: 256 }, translate: { functions: "mark" } })
    const b = runtime({ limits: { timeoutMs: 2000, maxValueDepth: 2 }, translate: { functions: "drop" } })
    // Deeper than the default limit of 32.
    const deep = "return JSON.parse('['.repeat(40) + ']'.repeat(40))"
    const fn = "return argKeys({ f: () => 1, x: 1 })"
    // Each run starts from the built-ins the other runtime's last run handed on.
    expect(await a.run("return 1")).toMatchObject({ ok: true })
    expect(await b.run(deep)).toMatchObject({ ok: false, error: { message: "RangeError: Value exceeds the maximum depth of 2." } })
    expect(await b.run("return 1")).toMatchObject({ ok: true })
    expect(await a.run(deep)).toMatchObject({ ok: true })
    expect(await b.run(fn)).toMatchObject({ ok: true, value: ["x"] })
    expect(await a.run(fn)).toMatchObject({ ok: true, value: ["f", "x"] })
    expect(await runtime().run(fn)).toMatchObject({ ok: false })
  })

  test("a run on another runtime, started from a host function, sees nothing of the calling run", async () => {
    const b = runtime()
    const a = runtime({
      globals: () => ({ ...globals(), nested: Host.fn(([code]) => b.run(code as string)) }),
    })
    const result = await a.run(`
      Object.prototype.mine = 1
      var leakedVar = "a"
      const seen = await nested("return [({}).mine, typeof leakedVar, typeof nested]")
      const changed = await nested("Object.prototype.polluted = 1; var leakedVar = 'b'; return 1")
      const clean = await nested("var leakedVar = 'b'; return typeof leakedVar")
      return [seen, changed.ok, clean.value, ({}).polluted, leakedVar, ({}).mine]`)
    expect(result).toMatchObject({ ok: true, value: [{ ok: true, value: [null, "undefined", "undefined"] }, true, "string", null, "a", 1] })
    // The calling run changed a built-in, so it handed nothing on; its nested clean run did.
    expect(idle.length).toBe(1)
    expect(digestDifference(fresh, realmDigest(idle[0]!))).toBeUndefined()
    expect(await a.run(probe)).toEqual(expected)
    expect(await b.run(probe)).toEqual(expected)
  })

  test("concurrent runs of several runtimes each get built-ins of their own", async () => {
    const runtimes = [runtime(), runtime(others["other limits"]), runtime(others["other translate options"])]
    const gate = Promise.withResolvers<void>()
    const results = await Promise.all(
      Array.from({ length: 60 }, async (_, i) => {
        if (i % 4 === 0) await gate.promise
        if (i === 13) gate.resolve()
        const rt = runtimes[i % 3]!
        if (i % 2 === 1) return rt.run(probe)
        const attack = i % 4 === 0 ? "Object.prototype.polluted = 1; Array.prototype.push(1); " : ""
        return rt.run(`${attack}var leakedVar = ${i}; api.leak = ${i}; console.count("a"); await echo(1); await echo(2); return ${i}`)
      }),
    )
    results.forEach((result, i) => {
      if (i % 2 === 1) expect(result).toEqual(expected)
      else expect(result).toMatchObject({ ok: true, value: i, logs: ["a: 1"] })
    })
    if (process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1") expect(idle.length).toBeGreaterThan(0)
    expect(idle.length).toBeLessThanOrEqual(8)
    expect(new Set(idle).size).toBe(idle.length)
    for (const ctx of idle) expect(digestDifference(fresh, realmDigest(ctx))).toBeUndefined()
    for (const rt of runtimes) expect(await rt.run(probe)).toEqual(expected)
  })
})

describe("a failed run hands on its built-ins only when it changed none of them", () => {
  test.each([
    ["a throw", "throw new Error('x')"],
    ["a TypeError from the VM", "null.x"],
    ["a throw from a sort comparator, mid-sort", "[3, 1, 2].sort(() => { throw new Error('x') })"],
    ["a throw from a callback of a built-in", "[1, 2].map(() => { throw new RangeError('x') })"],
    ["a rejected await", "await Promise.reject(new Error('x'))"],
    ["running out of stack", "const f = () => f(); f()"],
    ["a throw after its own objects changed", "const o = { a: 1 }; o.a = 2; class A {}; A.prototype.x = 1; throw o"],
  ])("unchanged: %s", async (_, attack) => {
    // In round-trip mode a run that slices is restored into a new runtime, which is never handed on.
    const result = await pair(attack)
    expect(result.ok).toBe(false)
    if (process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1") expect(result.handedOn).toBe(true)
  })

  test.each([
    ["Object.prototype", "Object.prototype.polluted = 1; throw new Error('x')"],
    ["a static", "Math.polluted = 1; null.x"],
    ["a method, then a throw from inside it", "Array.prototype.map = function () { throw new Error('x') }; [1].map((x) => x)"],
    ["a frozen built-in", "Object.freeze(JSON); throw new Error('x')"],
  ])("changed: %s", async (_, attack) => {
    expect(await pair(attack)).toEqual({ ok: false, handedOn: false })
  })

  test.each([
    ["setPrototypeOf", "Object.setPrototypeOf(Array.prototype, null)"],
    ["a __proto__ chain write", "({}).__proto__.polluted = 1"],
    ["Reflect", "Reflect.set(Object.prototype, 'polluted', 1)"],
    ["globalThis", "globalThis.polluted = 1"],
  ])("an unsupported operation (%s) fails the run and changes nothing", async (_, attack) => {
    expect(await pair(attack)).toEqual({ ok: false, handedOn: true })
  })
})

describe("a run that can't vouch for its built-ins keeps them", () => {
  test("a failed run with host work running, which ends later", async () => {
    const rt = runtime()
    await rt.run("return 1")
    const before = rt.idle()[0]
    const started = Promise.withResolvers<void>()
    const gate = Promise.withResolvers<void>()
    const ended = Promise.withResolvers<void>()
    const setup: Setup<never> = makeSetup({
      globals: () => ({
        ...globals(),
        wait: Host.fn(
          () => {
            started.resolve()
            return gate.promise.then(() => 1).finally(() => ended.resolve())
          },
          { type: "async" },
        ),
      }),
      limits: { timeoutMs: 2000 },
    })
    const failed = await finishExecution(
      startProgram(setup, "wait().then(() => { Object.prototype.late = 1 }); throw new Error('x')").run(),
    )
    expect(failed).toMatchObject({ ok: false })
    await started.promise
    expect(rt.idle()).toEqual([])
    gate.resolve()
    await ended.promise
    // Let whatever the call's settling queued run before looking.
    await new Promise<void>((resolve) => setImmediate(resolve))
    expect(before?.clean).toBe(true)
    expect(await rt.run(probe)).toEqual(expected)
  })

  test("a clean throw with a promise reaction still queued, with globalObject on", async () => {
    const rt = runtime({ globalObject: { name: "globalThis", undeclaredAssignment: "create" } })
    await rt.run("return 1")
    const before = rt.idle()[0]!
    const attack =
      "globalThis.leak = 1; created = 2; Promise.resolve().then(() => { Object.prototype.late = 1; globalThis.late = 1 }); throw new Error('x')"
    expect(await rt.run(attack)).toMatchObject({ ok: false })
    if (process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1") expect(rt.idle()[0]).toBe(before)
    expect(digestDifference(fresh, realmDigest(before))).toBeUndefined()
    expect(
      await rt.run("return [typeof leak, typeof created, typeof late, Object.keys(globalThis), ({}).late, typeof Promise.resolve]"),
    ).toMatchObject({ ok: true, value: ["undefined", "undefined", "undefined", [], null, "function"] })
  })

  test("a run that returned with host work running, which ends later", async () => {
    const rt = runtime()
    await rt.run("return 1")
    const before = rt.idle()[0]
    // The host call outlives the run; its continuation would change a built-in if it ever ran.
    expect(await rt.run("slow().then(() => { Object.prototype.late = 1 }); return 1")).toMatchObject({ ok: true })
    expect(rt.idle()).toEqual([])
    later.resolve()
    await Bun.sleep(5)
    expect(before?.clean).toBe(true)
    expect(await rt.run(probe)).toEqual(expected)
    expect(await rt.run(probe)).toEqual(expected)
  })

  test("a timeout, with or without a change", async () => {
    // Long enough for the probe at the end to finish in round-trip mode on a slow machine.
    const rt = runtime({ limits: { timeoutMs: 300 } })
    await rt.run("return 1")
    expect(await rt.run("Object.prototype.polluted = 1; while (true) {}")).toMatchObject({ error: { kind: "TimeoutExceeded" } })
    expect(rt.idle()).toEqual([])
    await rt.run("return 1")
    expect(await rt.run("while (true) {}")).toMatchObject({ error: { kind: "TimeoutExceeded" } })
    expect(rt.idle()).toEqual([])
    expect(await rt.run(probe)).toEqual(expected)
  })

  test("an interrupted run", async () => {
    const rt = runtime()
    await rt.run("return 1")
    const controller = new AbortController()
    const running = makeProgram(() => startProgram(rt.setup, "Array.prototype.polluted = 1; while (true) {}")).run({ signal: controller.signal })
    await Bun.sleep(10)
    controller.abort()
    await expect(running).rejects.toThrow()
    expect(rt.idle()).toEqual([])
    expect(await rt.run(probe)).toEqual(expected)
  })

  test("a suspended run and its resume, which starts from a new runtime", async () => {
    const rt = runtime()
    await rt.run("return 1")
    const idle = rt.idle()[0]
    const program = makeProgram(() => startProgram(rt.setup, "let n = 0; for (let i = 0; i < 1e7; i++) n++; return n"))
    const running = program.run()
    await Bun.sleep(1)
    const suspended = await program.suspend(undefined)
    expect(await running).toEqual(suspended)
    expect(suspended.ok).toBe("suspended")
    // The suspended run started from the idle runtime, and kept it.
    expect(rt.idle()).toEqual([])
    if (suspended.ok !== "suspended") return
    const resumed = await makeProgram(() => resumeProgram(rt.setup, suspended.state)).run()
    expect(resumed).toMatchObject({ ok: true, value: 1e7 })
    expect(rt.idle()).toEqual([])
    expect(idle).toBeDefined()
    expect(await rt.run(probe)).toEqual(expected)
    // A run that suspends on handed-on built-ins resumes like any other.
    const again = makeProgram(() => startProgram(rt.setup, "Object.prototype.mine = 2; let n = 0; for (let i = 0; i < 1e7; i++) n++; return n + ({}).mine"))
    const pending = again.run()
    await Bun.sleep(1)
    const saved = await again.suspend(undefined)
    await pending
    if (saved.ok !== "suspended") throw new Error("expected a suspended run")
    expect(await makeProgram(() => resumeProgram(rt.setup, saved.state)).run()).toMatchObject({ ok: true, value: 1e7 + 2 })
    expect(await rt.run(probe)).toEqual(expected)
  })
})

test("concurrent runs each get built-ins of their own, and the idle ones are capped", async () => {
  const rt = runtime()
  const gate = Promise.withResolvers<void>()
  const results = await Promise.all(
    Array.from({ length: 40 }, async (_, i) => {
      if (i % 4 === 0) await gate.promise
      if (i === 9) gate.resolve()
      return rt.run(i % 2 === 0 ? `var leakedVar = ${i}; api.leak = ${i}; console.count("a"); await echo(1); await echo(2); return ${i}` : probe)
    }),
  )
  results.forEach((result, i) => {
    if (i % 2 === 1) expect(result).toEqual(expected)
    else expect(result).toMatchObject({ ok: true, value: i, logs: ["a: 1"] })
  })
  // In round-trip mode every run with a host call continues in a restored runtime, which is never handed on.
  if (process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1") expect(rt.idle().length).toBeGreaterThan(0)
  expect(rt.idle().length).toBeLessThanOrEqual(8)
  expect(new Set(rt.idle()).size).toBe(rt.idle().length)
  for (const ctx of rt.idle()) expect(digestDifference(fresh, realmDigest(ctx))).toBeUndefined()
  expect(await rt.run(probe)).toEqual(expected)
})

test("reuse: false makes the built-ins for every run", async () => {
  const rt = runtime({ reuse: false })
  expect(rt.setup.idle).toBeUndefined()
  expect(await rt.run("var leakedVar = 1; return 1")).toMatchObject({ ok: true })
  expect(await rt.run(probe)).toEqual(expected)
})

test("each field of a runtime and its VM is either built-ins, checked by clean, or the run's, made again for each run", () => {
  // Kept for the next run: changing anything they hold makes the runtime not clean (`changed`, the protector).
  const builtIns = ["builtins", "prelude", "protector", "made", "intrinsicGlobals", "intrinsicScope"]
  // Made again by `reset` and `attach` for every run.
  const perRun = ["logs", "vm", "intrinsics", "hosts", "hostNamespaces", "sources", "globalScope", "modules", "moduleGlobals", "namespaces", "consoleState"]
  const ctx = new Interpreter<unknown>({ builtins: createBuiltins() })
  expect(Object.keys(ctx).sort()).toEqual([...builtIns, ...perRun].sort())
  const fields = ctx as unknown as Record<string, unknown>
  ctx.hosts = { shape: [] } as unknown as Interpreter<unknown>["hosts"]
  const before = new Map(Object.keys(ctx).map((key) => [key, fields[key]]))
  ctx.reset()
  for (const key of builtIns) expect(fields[key]).toBe(before.get(key))
  for (const key of perRun) expect([key, fields[key] === before.get(key)]).toEqual([key, false])
  expect(ctx.hosts).toBeUndefined()
  // A VM is never reused: each run gets a new one, so all of its fields are the run's. A new field still needs a
  // look: it must not hold anything shared with the built-ins that the run could change.
  expect(Object.keys(ctx.vm).sort()).toEqual(
    ["activeTag", "cellOutcomes", "cellTdzOwner", "ctx", "currentCell", "depth", "fault", "frames", "fuel", "hosts", "intrinsics", "onTagChange", "outcome", "pool", "redo", "scheduler", "sessionCells", "sliceStart", "sliced", "sourceCodes", "templates", "timerNow", "timers", "tripEvery", "turn", "unloadedCount", "valueDepth", "markFunctions", "globalObject", "globalCell"].sort(),
  )
  expect(ctx.vm).toBeInstanceOf(Vm)
})

test("the intrinsics hold their state only in what `changed` marks", () => {
  const ctx = new Interpreter<unknown>({ builtins: createBuiltins() })
  const made = (ctx as unknown as { made: ReadonlyArray<Obj> }).made
  // Objects, arrays, natives and prelude functions: their state is their properties, prototype, extensibility and
  // elements, which every write marks. Another class with state of its own would need its writes marked too.
  for (const value of made) expect([Obj, Arr, Native, Fn]).toContain(value.constructor as typeof Obj)
  // The only built-in array is Array.prototype, made empty: the VM's element fast path skips arrays whose prototype
  // isn't Array.prototype, so it never writes one.
  expect(made.filter((value) => value instanceof Arr).length).toBe(1)
  expect(made.find((value) => value instanceof Arr) === ctx.builtins.Array).toBe(true)
  expect((ctx.builtins.Array as Arr).items).toEqual([])
  expect(ctx.clean).toBe(true)
})

test("a finished program holds only its outcome, not the runtime a later run is using", async () => {
  // Each run's host globals hold a closure of their own; a later run that fails after changing a built-in keeps its
  // runtime, with them in it.
  const closures: Array<WeakRef<object>> = []
  const rt = Runtime.make({
    globals: () => {
      const closure = () => "mine"
      closures.push(new WeakRef(closure))
      return { mine: Host.fn(closure) }
    },
  })
  const first = rt.program("return mine()")
  expect(await first.run()).toMatchObject({ ok: true, value: "mine" })
  expect(await rt.execute("mine(); Math.touched = 1; throw new Error('b')")).toMatchObject({ ok: false })
  // A later run, so nothing holds the failed run as the most recent one.
  expect(await rt.execute("return 1")).toMatchObject({ ok: true })
  // A JIT compile still running on another thread can hold the failed run's VM for a moment: collect until it ends.
  for (let i = 0; i < 3 || (i < 200 && closures[1]!.deref() !== undefined); i++) {
    await Bun.sleep(1)
    Bun.gc(true)
  }
  expect(closures[1]!.deref()).toBeUndefined()
  // The finished program still answers a suspend with its outcome.
  expect(await first.suspend()).toMatchObject({ ok: true, value: "mine" })
})

describe("the same text compiles once", () => {
  test("a run of repeated text gives what its first run gave", async () => {
    const rt = runtime()
    const code = "const r = /a/g; r.exec('aaa'); const first = r.lastIndex; r.exec('aaa'); return [first, r.lastIndex, /b/y.lastIndex]"
    const first = await rt.run(code)
    expect(first).toMatchObject({ ok: true, value: [1, 2, 0] })
    expect(await rt.run(code)).toEqual(first)
  })

  test("compiling a text again gives the same program, until 64 others came after it", () => {
    const text = (n: number) => `return ${n} // reuse test`
    const first = compileProgram(text(0))
    expect(compileProgram(text(0))).toEqual(first)
    if (!first.ok) throw new Error("expected a program")
    expect((compileProgram(text(0)) as typeof first).value).toBe(first.value)
    for (let n = 1; n <= 64; n++) compileProgram(text(n))
    expect((compileProgram(text(0)) as typeof first).value).not.toBe(first.value)
    expect(compileProgram("return (")).toMatchObject({ ok: false })
  })

  test("one cache, with one limit, holds compiled sources", async () => {
    const sources: Array<WeakRef<object>> = []
    const compile = (text: string) => {
      const compiled = compileProgram(text)
      if (!compiled.ok) throw new Error("expected a program")
      sources.push(new WeakRef(compiled.value.source))
    }
    for (let n = 0; n < 64; n++) compile(`return ${n} // one cache`)
    compile(`return 1 // ${"x".repeat(100_001)}`)
    // A few collections a tick apart: a reference left on the stack or in a register can hold one object for a moment.
    for (let i = 0; i < 3; i++) {
      await Bun.sleep(1)
      Bun.gc(true)
    }
    expect(sources.filter((source) => source.deref() !== undefined).length).toBeLessThanOrEqual(64)
    expect(sources[64]!.deref()).toBeUndefined()
  })

  test("a compile that failed is compiled again next time", () => {
    // Nested deeper than the compiler's host stack: a RangeError, which may not happen on another try.
    const text = `const f = () => f; f${"()".repeat(45_000)}; return 1`
    const first = compileProgram(text)
    if (!first.ok) throw new Error("expected a program")
    expect(first.value.codes).toBeInstanceOf(RangeError)
    const again = compileProgram(text)
    expect(again.ok && again.value).not.toBe(first.value)
  })
})
