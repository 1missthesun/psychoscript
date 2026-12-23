import { describe, expect, test } from "bun:test"

// A run that can't make progress must end. These run in a child process with a kill timer: a synchronous spin would
// hold the test runner's own thread, where no test timeout can stop it.
const inChild = async (code: string) => {
  const child = Bun.spawn(["bun", "-e", code], { stdout: "pipe", stderr: "pipe" })
  let killed = false
  const timer = setTimeout(() => {
    killed = true
    child.kill()
  }, 5_000)
  const [stdout, stderr, exit] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ])
  clearTimeout(timer)
  expect({ killed, exit, stderr }).toEqual({ killed: false, exit: 0, stderr: "" })
  return JSON.parse(stdout) as unknown
}

const src = (path: string) => JSON.stringify(new URL(`../src/${path}`, import.meta.url).href)

describe("fault progress", () => {
  test("a binding still unloaded right after loading it fails the cell instead of loading it forever", async () => {
    const result = await inChild(`
      import { CellSession } from ${src("runtime/session.ts")}
      import { makeSetup } from ${src("runtime/options.ts")}
      const blobs = new Map()
      let gets = 0
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, bytes); return key },
        get: (key) => { gets++; return blobs.get(key) },
      }
      const session = CellSession.create(makeSetup({}), { store })
      await session.runCell("let x = { a: 1 }; const read = () => x.a")
      await session.unload(["x"])
      // Break the invariant a load relies on: the closure's cell holds the group, but no binding does any more.
      const entry = session.bindingsMap.get("x")
      entry.cell = new entry.cell.constructor(2)
      const message = await session.runCell("read()").then((r) => r.ok ? "completed" : r.error.message, (e) => String(e))
      console.log(JSON.stringify({ message, gets }))
    `)
    expect(result).toEqual({
      message: "SnapshotError: Loading the session binding 'x' from the store left it unloaded, so the cell can't continue.",
      gets: 1,
    })
  })

  test("loads a store answers at once still let timeouts fire", async () => {
    const result = await inChild(`
      import { CANCELLED, Driver } from ${src("runtime/driver.ts")}
      import { UnloadedCell } from ${src("opcodes.ts")}
      // A VM that faults on a new group every time, and a store that answers at once without loading anything.
      let faults = 0
      const vm = { activeTag: undefined, fireTimers: () => {}, run: () => ({ kind: "fault", unloaded: new UnloadedCell("k" + faults++, ["x"]) }) }
      const driver = new Driver(vm, undefined, false, () => {})
      setTimeout(() => driver.cancel(), 20)
      console.log(JSON.stringify({ cancelled: (await driver.run()) === CANCELLED, faulted: faults > 1 }))
    `)
    expect(result).toEqual({ cancelled: true, faulted: true })
  })

  test("timeoutMs stops a cell loading many bindings from an async wrapper over a synchronous store", async () => {
    // Loading all 3,000 takes several times the 30 ms timeout; `get` is `async`, so each load settles in microtasks.
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: async (key) => blobs.get(key),
      }
      const n = 3000
      const session = Runtime.make({ limits: { timeoutMs: 30 } }).experimental.session({ store })
      for (let c = 0; c < n; c += 250) {
        const r = await session.eval(Array.from({ length: 250 }, (_, j) => "const b" + (c + j) + " = [" + (c + j) + ", {}]").join("\\n"))
        if (!r.ok) throw new Error(r.error.message)
      }
      await session.unload()
      const sum = Array.from({ length: n }, (_, i) => "total += b" + i + "[0]").join("\\n")
      const r = await session.eval("let total = 0\\n" + sum + "\\ntotal")
      console.log(JSON.stringify(r.ok ? { value: r.value } : { kind: r.error.kind }))
    `)
    expect(result).toEqual({ kind: "TimeoutExceeded" })
  })

  test("a cell redeclaring unloaded bindings loads them in concurrent batches, and prepares once more after", async () => {
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let gets = 0
      const issued = []
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: async (key) => { gets++; await null; issued.push(gets); return blobs.get(key) },
      }
      const session = Runtime.make().experimental.session({ store })
      for (let i = 0; i < 50; i++) await session.eval("const b" + i + " = { v: " + i + " }")
      await session.unload()
      const r = await session.eval(Array.from({ length: 50 }, (_, i) => "const b" + i + " = " + i).join("\\n") + "\\nb49")
      console.log(JSON.stringify({ value: r.ok ? r.value : r.error.message, gets, firstSettledAfter: issued[0] }))
    `)
    // A batch of 16 reads starts before the first settles. One at a time, the first would settle before the second
    // started, and the cell would be prepared 51 times.
    expect(result).toEqual({ value: 49, gets: 50, firstSettledAfter: 16 })
  })

  for (const stop of ["timeoutMs", "abort"] as const) {
    test(`${stop} stops a cell waiting on a store read that never settles to redeclare a binding`, async () => {
      const result = await inChild(`
        import { Runtime } from ${src("index.ts")}
        const blobs = new Map()
        const store = {
          put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
          get: () => new Promise(() => {}),
        }
        const session = Runtime.make(${stop === "timeoutMs" ? "{ limits: { timeoutMs: 30 } }" : "{}"}).experimental.session({ store })
        await session.eval("const a = { v: 1 }")
        await session.unload()
        const controller = new AbortController()
        setTimeout(() => controller.abort(), 10)
        const r = await session.eval("const a = 2; a", ${stop === "abort" ? "{ signal: controller.signal }" : "{}"}).then(
          (r) => (r.ok ? r.value : r.error.kind),
          (e) => e.name,
        )
        const next = await session.eval("1 + 1")
        console.log(JSON.stringify({ r, next: next.ok ? next.value : next.error.message }))
      `)
      expect(result).toEqual({ r: stop === "timeoutMs" ? "TimeoutExceeded" : "AbortError", next: 2 })
    })
  }

  test("a cell after one that timed out on a store read that never settles reads the store again", async () => {
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let gets = 0
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: (key) => (++gets === 1 ? new Promise(() => {}) : Promise.resolve(blobs.get(key))),
      }
      const session = Runtime.make({ globalObject: { name: "globalThis" }, limits: { timeoutMs: 50 } }).experimental.session({ store })
      await session.eval("globalThis.x = 1")
      await session.unload(["globalThis"])
      const first = await session.eval("x")
      const second = await session.eval("x")
      console.log(JSON.stringify({ first: first.ok ? first.value : first.error.kind, second: second.ok ? second.value : second.error.kind, gets }))
    `)
    expect(result).toEqual({ first: "TimeoutExceeded", second: 1, gets: 2 })
  })


  // A cell redeclaring 3,000 unloaded bindings: loading them all takes several times its 30 ms timeout or 10 ms abort.
  const redeclaring = (store: "sync" | "async", stop: "timeoutMs" | "abort") => `
    import { Runtime } from ${src("index.ts")}
    const blobs = new Map()
    let gets = 0
    const store = {
      put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
      get: ${store === "sync" ? "(key) => (gets++, blobs.get(key))" : "async (key) => (gets++, blobs.get(key))"},
    }
    const n = 3000
    const session = Runtime.make(${stop === "timeoutMs" ? "{ limits: { timeoutMs: 30 } }" : "{}"}).experimental.session({ store })
    for (let c = 0; c < n; c += 10) {
      await session.eval(Array.from({ length: 10 }, (_, j) => "const b" + (c + j) + " = { v: " + (c + j) + " }").join("\\n"))
    }
    await session.unload()
    const controller = new AbortController()
    setTimeout(() => controller.abort(), 10)
    const code = Array.from({ length: n }, (_, i) => "const b" + i + " = " + i).join("\\n") + "\\nb0"
    const r = await session.eval(code, ${stop === "abort" ? "{ signal: controller.signal }" : "{}"}).then(
      (r) => (r.ok ? "completed" : r.error.kind),
      (e) => e.name,
    )
    const next = await session.eval("1 + 1")
    console.log(JSON.stringify({ r, stoppedEarly: gets < n, next: next.ok ? next.value : next.error.message }))
  `
  for (const store of ["sync", "async"] as const) {
    for (const stop of ["timeoutMs", "abort"] as const) {
      test(`${stop} stops a cell redeclaring many unloaded bindings from a ${store} store between batches`, async () => {
        expect(await inChild(redeclaring(store, stop))).toEqual({
          r: stop === "timeoutMs" ? "TimeoutExceeded" : "AbortError",
          stoppedEarly: true,
          next: 2,
        })
      })
    }
  }

  for (const first of ["rejects", "settles late"] as const) {
    test(`a store read that throws while another ${first} fails the cell, observed and with nothing loaded later`, async () => {
      const result = await inChild(`
        import { Runtime } from ${src("index.ts")}
        const blobs = new Map()
        let calls = 0
        const store = {
          put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
          get: (key) => {
            calls++
            if (calls === 1) {
              return ${first === "rejects" ? 'Promise.reject(new Error("first fails"))' : "new Promise((resolve) => setTimeout(() => resolve(blobs.get(key)), 50))"}
            }
            if (calls === 2) throw new Error("second throws")
            return blobs.get(key)
          },
        }
        const unhandled = []
        process.on("unhandledRejection", (error) => unhandled.push(String(error)))
        const session = Runtime.make().experimental.session({ store })
        await session.eval("const a = { v: 1 }")
        await session.eval("const b = { v: 2 }")
        await session.unload()
        const r = await session.eval("const a = 1; const b = 2; a + b")
        await new Promise((resolve) => setTimeout(resolve, 120))
        const loaded = session.bindings().map((binding) => binding.name + ":" + binding.loaded)
        console.log(JSON.stringify({ failed: !r.ok, unhandled, loaded }))
      `)
      expect(result).toEqual({ failed: true, unhandled: [], loaded: ["a:false", "b:false"] })
    })
  }

  test("waiting on a store read leaves no abort listener or deadline timer behind, whichever ends it", async () => {
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: () => new Promise(() => {}),
      }
      const listening = (signal) => {
        let count = 0
        const add = signal.addEventListener.bind(signal)
        const remove = signal.removeEventListener.bind(signal)
        signal.addEventListener = (...args) => (count++, add(...args))
        signal.removeEventListener = (...args) => (count--, remove(...args))
        return () => count
      }
      // Deadline timers (the 5 s one) still pending.
      const pending = new Set()
      const setTimer = globalThis.setTimeout
      const clearTimer = globalThis.clearTimeout
      globalThis.setTimeout = (fn, ms, ...args) => {
        const id = setTimer(() => (pending.delete(id), fn()), ms, ...args)
        if (ms >= 1000) pending.add(id)
        return id
      }
      globalThis.clearTimeout = (id) => (pending.delete(id), clearTimer(id))
      const timing = Runtime.make({ limits: { timeoutMs: 20 } }).experimental.session({ store })
      const aborting = Runtime.make({ limits: { timeoutMs: 5000 } }).experimental.session({ store })
      for (const session of [timing, aborting]) {
        for (let i = 0; i < 4; i++) await session.eval("const a" + i + " = { v: 1 }")
        await session.unload()
      }
      const signal = new AbortController().signal
      const listeners = listening(signal)
      for (let i = 0; i < 4; i++) await timing.eval("const a" + i + " = 2", { signal })
      const controller = new AbortController()
      const aborted = listening(controller.signal)
      setTimer(() => controller.abort(), 10)
      const r = await aborting.eval("const a0 = 2", { signal: controller.signal }).then(() => "completed", (e) => e.name)
      console.log(JSON.stringify({ afterTimeouts: listeners(), r, afterAbort: aborted(), timers: pending.size }))
    `)
    expect(result).toEqual({ afterTimeouts: 0, r: "AbortError", afterAbort: 0, timers: 0 })
  })


  test("reads a failed redeclaration gave up on aren't reused by a later cell while another cell runs", async () => {
    const result = await inChild(`
      import { Host, Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let gets = 0
      let failing = true
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: (key) => {
          gets++
          if (!failing) return Promise.resolve(blobs.get(key))
          return key === "k0" ? Promise.reject(new Error("store unavailable")) : new Promise(() => {})
        },
      }
      const release = Promise.withResolvers()
      const runtime = Runtime.make({
        globals: () => ({ wait: Host.fn(() => release.promise, { type: "async", idempotent: true }) }),
      })
      const session = runtime.experimental.session({ store })
      await session.eval("const a = { v: 1 }")
      await session.eval("const b = { v: 2 }")
      await session.unload()
      // Keeps a cell running, so the session never goes idle.
      const other = session.eval("await wait(); 5")
      const failed = await session.eval("const a = 1; const b = 2")
      failing = false
      const getsBefore = gets
      const controller = new AbortController()
      setTimeout(() => controller.abort(), 1000)
      const read = await session.eval("b.v", { signal: controller.signal }).then((r) => (r.ok ? r.value : r.error.message), (e) => e.name)
      const released = performance.now()
      release.resolve(null)
      const done = await other
      console.log(JSON.stringify({
        failed: failed.ok ? "completed" : failed.error.message,
        read,
        freshRead: gets > getsBefore,
        other: done.ok ? done.value : done.error.message,
        otherPromptly: performance.now() - released < 100,
      }))
    `)
    expect(result).toEqual({ failed: "store unavailable", read: 2, freshRead: true, other: 5, otherPromptly: true })
  })

  test("a redeclaration whose time runs out while it's prepared reads nothing", async () => {
    // Parsing and compiling this cell takes longer than its 10 ms, so no store read should start.
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let gets = 0
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: async (key) => (gets++, blobs.get(key)),
      }
      const session = Runtime.make({ limits: { timeoutMs: 10 } }).experimental.session({ store })
      await session.eval("const a = { v: 1 }")
      await session.unload()
      const filler = Array.from({ length: 10000 }, (_, i) => "function f" + i + "(x) { return [x, { y: x + " + i + " }] }").join("\\n")
      const r = await session.eval("const a = 1\\n" + filler + "\\na")
      console.log(JSON.stringify({ r: r.ok ? r.value : r.error.kind, gets }))
    `)
    expect(result).toEqual({ r: "TimeoutExceeded", gets: 0 })
  })

  test("a redeclaration whose time runs out after its last read never starts", async () => {
    // The read takes the cell to 5 ms before its deadline, then preparing it again (a large source, parsed, compiled and
    // hashed) takes it past: the cell must fail without calling the host.
    const result = await inChild(`
      import { Host, Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let started
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: (key) => {
          while (Date.now() < started + 25) {}
          return blobs.get(key)
        },
      }
      let called = 0
      const runtime = Runtime.make({
        limits: { timeoutMs: 30 },
        globals: () => ({ called: Host.fn(() => (called++, null)) }),
      })
      const session = runtime.experimental.session({ store })
      await session.eval("const a = { v: 1 }")
      await session.unload()
      const code = "const a = 1\\nconst text = '" + "x".repeat(8_000_000) + "'\\ncalled()"
      started = Date.now()
      const r = await session.eval(code)
      console.log(JSON.stringify({ r: r.ok ? "completed" : r.error.kind, called }))
    `)
    expect(result).toEqual({ r: "TimeoutExceeded", called: 0 })
  })

})
