import { expect, test } from "bun:test"
import { Effect } from "effect"
import { Host as EffectHost, Runtime as EffectRuntime } from "../src/effect/index.js"
import { fromBytes, Host, Runtime, SnapshotError, StreamingResponse, toBytes } from "../src/index.js"

const evalOk = async (session: Runtime.Session, code: string, options?: Runtime.ExecuteOptions) => {
  const result = await session.eval(code, options)
  if (!result.ok) throw new Error(result.error.message)
  return result.value
}

test("top-level declarations persist across calls, including destructuring and block var", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    let [a] = [1]
    const { b } = { b: 2 }
    if (true) { var c = 3; let hidden = 9 }
    function f() { return a + b + c }
    class C { get n() { return f() } }
  `,
  )
  expect(await evalOk(session, "return [a, b, c, f(), new C().n, typeof hidden]")).toEqual([
    1,
    2,
    3,
    6,
    6,
    "undefined",
  ])
  expect(await evalOk(session, "var c; c")).toBe(3)
  expect(session.bindings().map(({ name, kind }) => [name, kind])).toEqual([
    ["a", "let"],
    ["b", "const"],
    ["C", "class"],
    ["f", "function"],
    ["c", "var"],
  ])
})

test("redeclarations share live boxes with earlier closures and reject kind mismatches", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    let n = 1; const k = 2; var v = 3
    function f() { return 4 }
    class C { value() { return 5 } }
    const instance = new C()
    const read = () => () => [n, k, v, f(), new C().value(), instance.value()]
  `,
  )
  await evalOk(session, "n = 7; v = 9")
  expect(await evalOk(session, "read()()")).toEqual([7, 2, 9, 4, 5, 5])
  expect(
    await evalOk(
      session,
      `
    let n = n + 1; const k = 10; var v = 11
    function f() { return 12 }
    class C { value() { return 13 } }
    read()()
  `,
    ),
  ).toEqual([8, 10, 11, 12, 13, 5])
  expect(await session.eval("k = 99")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  expect(await session.eval("var k = 99")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("function k() {}")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("let n; let n")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("let z = 1; const z = 2")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("   ")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  // const <-> let redeclaration is allowed across cells and shares the same live cell with earlier closures.
  expect(await session.eval("let k = (() => { throw 'boom' })()")).toMatchObject({ ok: false })
  expect(await session.eval("k = 50")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  expect(await evalOk(session, "let k = 99; k = 100; [k, read()()[1]]")).toEqual([100, 100])
  expect(await evalOk(session, "const k = 10; k")).toBe(10)
  expect(await session.eval("k = 11")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
})

test("save and restore preserves values, closures, shadowing, shared identity, and outer compilation", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session()
  await evalOk(session, "let tax = 0.1; const shared = { count: 1 }; const alias = shared")
  await evalOk(
    session,
    `
    const makeMap = () => new Map([["a", 1]])
    function total(price) { return Math.round(price * (1 + tax)) }
    const readLater = () => later
    const writeLater = () => { later = 9 }
  `,
  )
  await evalOk(session, "tax = 0.2; shared.count = 42; let Map = class Fake {}; const later = 7")

  const bytes = toBytes(session.save())
  const restored = runtime.experimental.restore(bytes)

  expect(
    await evalOk(
      restored,
      "[total(100), shared === alias, alias.count, readLater(), makeMap() instanceof Map, new Map() instanceof Map]",
    ),
  ).toEqual([120, true, 42, 7, false, true])
  expect(await restored.eval("writeLater()")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("ReferenceError") },
  })

  // Continuing after restore creates new unique cell ids and survives a second round-trip.
  await evalOk(restored, "tax = 0.5; const fn2 = () => total(10)")
  const restored2 = runtime.experimental.restore(restored.save())
  expect(await evalOk(restored2, "fn2()")).toBe(15)
  await evalOk(restored2, "const tax = 1; const fConst = () => tax")
  await evalOk(restored2, "let tax = 2; tax = 3")
  const restored3 = runtime.experimental.restore(toBytes(restored2.save()))
  expect(await evalOk(restored3, "[fConst(), (tax = 4, fConst())]")).toEqual([3, 4])
})

test("save prunes cell sources not referenced by live functions or error stacks", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session()
  await evalOk(session, "let x = 1; function getX() { return x }")
  await evalOk(session, "x = 2")
  await evalOk(session, "const data = [1, 2, 3]")
  await evalOk(session, "const err = new Error('boom')")

  const snap1 = session.save()
  // Only cell-1 is retained; Error stacks are materialized strings so cell-4 doesn't need its source.
  expect(snap1.header.sources.map((s) => s.id)).toEqual(["cell-1"])

  // Overwriting the only function drops cell-1 and keeps only the new defining cell.
  await evalOk(session, "function getX() { return 0 }")
  const snap2 = session.save()
  expect(snap2.header.sources.map((s) => s.id)).toEqual(["cell-5"])

  const restored = runtime.experimental.restore(toBytes(snap2))
  expect(await evalOk(restored, "[x, data.length, getX(), err.message]")).toEqual([2, 3, 0, "boom"])
  // New cell id never collides with a previously saved cell id (cell-6 was the read above).
  await evalOk(restored, "const after = () => x + 1")
  const snap3 = restored.save()
  expect(snap3.header.sources.map((s) => s.id)).toEqual(["cell-5", "cell-7"])
})

test("a throw keeps partial mutations and rolls back uninitialized declarations, across save/restore", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session()
  await evalOk(session, "let n = 1, escaped; const o = {}; const old = 8")
  expect(
    await session.eval(`
    n = 2
    o.n = 3
    escaped = () => missing
    let ready = 4, missing = (() => { throw "failed" })()
    const skipped = 5
    var hoisted = 6
    function f() { return ready }
  `),
  ).toMatchObject({ ok: false, error: { message: expect.stringContaining("failed") } })

  // Both hot and restored sessions keep partial mutations and adopt the orphan TDZ cell later.
  const restored = runtime.experimental.restore(toBytes(session.save()))
  for (const s of [session, restored]) {
    expect(await evalOk(s, "[n, o.n, f(), hoisted, typeof missing, typeof skipped]")).toEqual([
      2,
      3,
      4,
      null,
      "undefined",
      "undefined",
    ])
    expect(await s.eval("const old = (() => { throw 'failed' })()")).toMatchObject({ ok: false })
    expect(await evalOk(s, "old")).toBe(8)
    expect(await s.eval("escaped()")).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("ReferenceError") },
    })
    expect(await evalOk(s, "let missing = 9; escaped()")).toBe(9)
  }
})

test("existing internal cycle ban is preserved inside sessions", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(session, "const o = {}")
  expect(await session.eval("o.self = o")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("circular") },
  })
})

test("host globals are built once per session; saved refs, per-cell bindings, and runId work", async () => {
  let builds = 0
  const seenRunIds: Array<string> = []
  const runtime = Runtime.make({
    globals: (run) => {
      builds++
      return {
        tag: "host-tag",
        who: Host.fn(() => {
          seenRunIds.push(run.id)
          return run.id
        }),
      }
    },
  })
  const session = runtime.experimental.session({ runId: "r0", bindings: { base: "session-base" } })
  expect(builds).toBe(1)

  // Save a reference to the host function; it stays wired to the live run context without rebuilding globals.
  expect(
    await evalOk(session, "const savedWho = who; [savedWho(), base, input, tag]", {
      runId: "r1",
      bindings: { input: "one", tag: "blocked-by-host" },
    }),
  ).toEqual(["r1", "session-base", "one", "host-tag"])
  expect(builds).toBe(1)

  // Per-cell bindings do not leak into the next call; session bindings persist across calls and restore.
  expect(await evalOk(session, "[savedWho(), base, typeof input]", { runId: "r2" })).toEqual([
    "r2",
    "session-base",
    "undefined",
  ])
  expect(builds).toBe(1)
  expect(seenRunIds).toEqual(["r1", "r2"])

  const restored = runtime.experimental.restore(toBytes(session.save()))
  expect(builds).toBe(2)
  expect(await evalOk(restored, "[savedWho(), base, typeof input]", { runId: "r3" })).toEqual([
    "r3",
    "session-base",
    "undefined",
  ])
})

test("per-cell bindings temporarily shadow session bindings without overwriting them", async () => {
  const session = Runtime.make().experimental.session({ bindings: { x: "session" } })
  expect(await evalOk(session, "x", { bindings: { x: "call" } })).toBe("call")
  expect(await evalOk(session, "x")).toBe("session")
})

test("await, microtask drain, abort, interrupt of pending host work, and concurrency guard", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  let leakedAborted = false
  let danglingAborted = false
  const runtime = Runtime.make({
    globals: () => ({
      double: Host.fn(async ([n]) => Number(n) * 2, { type: "async" }),
      wait: Host.fn(
        (_args, call) => {
          started.resolve()
          call.signal.addEventListener("abort", () => {
            leakedAborted = true
          })
          return gate.promise
        },
        { type: "async" },
      ),
      hang: Host.fn(
        (_args, call) => {
          call.signal.addEventListener("abort", () => {
            danglingAborted = true
          })
          return new Promise(() => {})
        },
        { type: "async" },
      ),
    }),
  })
  const session = runtime.experimental.session()
  expect(await evalOk(session, "let n = await double(6); n")).toBe(12)
  await evalOk(session, "Promise.resolve(3).then((v) => { n += v }); null")
  expect(await evalOk(session, "n")).toBe(15)

  // Concurrent eval and save while running are rejected.
  const controller = new AbortController()
  const pending = session.eval("n++; let never = await wait()", { signal: controller.signal })
  await started.promise
  await expect(session.eval("n = 0")).rejects.toThrow("A cell is already running")
  expect(() => session.save()).toThrow(Runtime.SuspendError)

  controller.abort("stop")
  await expect(pending).rejects.toMatchObject({ name: "AbortError", cause: "stop" })
  expect(leakedAborted).toBe(true)
  gate.resolve(10)
  expect(await evalOk(session, "[n, typeof never]")).toEqual([16, "undefined"])

  // Unawaited host call is interrupted when a cell finishes; awaiting it later rejects with a catchable Error.
  await evalOk(session, "const dangling = hang(); 1")
  expect(danglingAborted).toBe(true)
  const restored = runtime.experimental.restore(toBytes(session.save()))
  for (const s of [session, restored]) {
    expect(await s.eval("await dangling")).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("cancelled when the previous cell ended") },
    })
    expect(await evalOk(s, "try { await dangling } catch (e) { return e.message }")).toContain(
      "cancelled when the previous cell ended",
    )
  }
})

test("unsaveable host values like StreamingResponse degrade cleanly across save/restore", async () => {
  const runtime = Runtime.make({
    globals: () => ({
      stream: Host.fn(() => new StreamingResponse(new Response("hello"))),
    }),
  })
  const session = runtime.experimental.session()
  await evalOk(session, "const res = stream(); const status = res.status; null")
  const restored = runtime.experimental.restore(toBytes(session.save()))
  expect(await evalOk(restored, "status")).toBe(200)
  expect(await restored.eval("await res.text()")).toMatchObject({ ok: false })
})

test("snapshot validation enforces strict build, maxBytes, and rejects cross-API snapshots", async () => {
  const r1 = Runtime.make({ globals: () => ({ a: Host.fn(() => 1) }) })
  const session = r1.experimental.session()
  await evalOk(session, "const x = 42")
  const snap = session.save()

  expect(() => session.save({ maxBytes: 10 })).toThrow(Runtime.SuspendError)

  const tampered = fromBytes(toBytes(snap)) as { header: { build: string } }
  tampered.header.build = "other-build"
  expect(() => r1.experimental.restore(tampered as unknown as typeof snap)).toThrow(SnapshotError)

  // Session snapshot cannot be passed to Runtime.resume().
  await expect(r1.resume(snap).run()).rejects.toThrow(SnapshotError)

  // Mid-run snapshot cannot be passed to runtime.experimental.restore().
  const started = Promise.withResolvers<void>()
  const rPark = Runtime.make({
    globals: () => ({
      park: Host.fn(
        () => {
          started.resolve()
          return new Promise(() => {})
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  const prog = rPark.program("await park()")
  const running = prog.run()
  await started.promise
  const suspended = await prog.suspend()
  await running
  expect(suspended.ok).toBe("suspended")
  if (suspended.ok === "suspended") {
    expect(() => rPark.experimental.restore(suspended.state)).toThrow(SnapshotError)
  }
})

test("bindings() is shallow, bounded, and never invokes getters", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    let label = "hello"
    const items = [1, 2]
    const o = { get fail() { throw "getter ran" } }
    const buf = new Uint8Array(12)
    const large = "x".repeat(200)
  `,
  )
  expect(session.bindings()).toEqual([
    { name: "label", kind: "let", type: "string", sizeHint: 5, preview: '"hello"', cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "items", kind: "const", type: "object", sizeHint: 2, preview: "[Array]", cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "o", kind: "const", type: "object", sizeHint: 1, preview: "[Object]", cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "buf", kind: "const", type: "object", sizeHint: 12, preview: "[Uint8Array]", cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "large", kind: "const", type: "string", sizeHint: 200, preview: `"${"x".repeat(80)}"…`, cellId: "cell-1", lastCell: 1, loaded: true },
  ])
})

test("psychoscript/effect supports experimental.session and experimental.restore", async () => {
  const runtime = EffectRuntime.make({
    globals: () => ({ getNumber: EffectHost.fn(() => Effect.succeed(3), { type: "async" }) }),
  })
  const session = runtime.experimental.session()
  expect(await Effect.runPromise(session.eval("const n = await getNumber(); n"))).toMatchObject({ ok: true, value: 3 })
  const bytes = toBytes(await Effect.runPromise(session.save()))
  const restored = await Effect.runPromise(runtime.experimental.restore(bytes))
  expect(await Effect.runPromise(restored.eval("n * 4"))).toMatchObject({ ok: true, value: 12 })
  expect(restored.bindings()).toHaveLength(1)
})
const makeMemoryStore = (delayMs = 0) => {
  const blobs = new Map<string, Uint8Array>()
  const gets: Array<string> = []
  let seq = 0
  const store: Runtime.SessionStore = {
    put(bytes) {
      const key = `blob_${++seq}`
      const copy = new Uint8Array(bytes)
      if (delayMs === 0) {
        blobs.set(key, copy)
        return key
      }
      return new Promise((resolve) =>
        setTimeout(() => {
          blobs.set(key, copy)
          resolve(key)
        }, delayMs),
      )
    },
    get(key) {
      gets.push(key)
      const data = blobs.get(key)
      if (data === undefined) throw new Error(`missing blob ${key}`)
      if (delayMs === 0) return data
      return new Promise((resolve) => setTimeout(() => resolve(data), delayMs))
    },
  }
  return { store, blobs, gets }
}

test("sync store unloads cold bindings, preserves summaries, and faults lazily on demand", async () => {
  const { store, gets } = makeMemoryStore(0)
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ store })

  await evalOk(session, "const huge = 'ERR\\n'.repeat(5000); const countErr = () => huge.split('ERR').length - 1")
  await evalOk(session, "const untouched = { value: 99 }")
  await evalOk(session, "let overwriteMe = 'old-big-value'")
  await evalOk(session, "const keepMe = 7")

  // Unload huge, untouched, and overwriteMe while keeping countErr and keepMe hot.
  const res = await session.unload(["huge", "untouched", "overwriteMe"])
  expect([...res.unloaded].sort()).toEqual(["huge", "overwriteMe", "untouched"])
  expect(res.skipped).toEqual([])
  expect(gets).toEqual([])

  // bindings() keeps cached summaries without reading the store.
  const hugeInfo = session.bindings().find((b) => b.name === "huge")!
  expect(hugeInfo).toMatchObject({ loaded: false, type: "string", sizeHint: 20000, storeKey: expect.any(String) })
  expect(gets).toEqual([])

  // Untaken conditional branch never faults `untouched`.
  expect(await evalOk(session, "if (false) untouched.value; keepMe")).toBe(7)
  expect(gets).toEqual([])

  // Assigning to a solo unloaded binding overwrites without reading disk.
  expect(await evalOk(session, "overwriteMe = 'fresh'; overwriteMe")).toBe("fresh")
  expect(gets).toEqual([])

  // Assigning to an unloaded const rejects without reading disk.
  expect(await session.eval("untouched = 1")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'untouched'") },
  })
  expect(gets).toEqual([])

  // Hot closure over unloaded `huge` faults `huge` back in seamlessly.
  expect(await evalOk(session, "countErr()")).toBe(5000)
  expect(gets).toHaveLength(1)
  expect(session.bindings().find((b) => b.name === "huge")?.loaded).toBe(true)
  expect(session.bindings().find((b) => b.name === "untouched")?.loaded).toBe(false)
})

test("async store faults without blocking the event loop and supports cold lazy restore", async () => {
  const { store, gets } = makeMemoryStore(25)
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ store })

  await evalOk(session, "const a = { items: [1, 2, 3] }; const helper = (x) => a.items.length + x")
  await evalOk(session, "const cold = 'never-read'.repeat(1000)")
  await session.unload()

  // Root snapshot stays near empty-session baseline (~5.4 KB) instead of holding the 10 KB unloaded string.
  const rootBytes = toBytes(session.save())
  expect(rootBytes.byteLength).toBeLessThan(8000)

  // Restoring without a store fails loudly.
  expect(() => runtime.experimental.restore(rootBytes)).toThrow(SnapshotError)

  const restored = runtime.experimental.restore(rootBytes, { store })
  expect(gets).toEqual([])

  // While async store.get is pending (25ms x 2 blobs: `helper` then `a`), event-loop timers keep firing.
  let ticks = 0
  const interval = setInterval(() => {
    ticks++
  }, 5)
  try {
    expect(await evalOk(restored, "helper(10)")).toBe(13)
  } finally {
    clearInterval(interval)
  }
  expect(ticks).toBeGreaterThanOrEqual(2)
  // `cold` was never touched, so only `helper` and `a` were read.
  expect(gets).toHaveLength(2)
  expect(restored.bindings().find((b) => b.name === "cold")?.loaded).toBe(false)
})

test("shared objects, ArrayBuffers, and private closure state unload as one island and respect pinned roots", async () => {
  const { store, gets } = makeMemoryStore(0)
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ store })

  await evalOk(
    session,
    `
    const shared = { n: 1 }; const alias = shared
    const ab = new ArrayBuffer(8); const view1 = new Uint8Array(ab); const view2 = new DataView(ab)
    view1[0] = 42
    const pair = (() => { let s = 10; return [() => s, (v) => { s = v }] })()
    const getS = pair[0]; const setS = pair[1]
    const hotObj = { id: 1 }; const linkedToHot = { ref: hotObj }
    const protoObj = { tag: "p" }; Object.prototype.sharedTag = protoObj
    const linkedToProto = { p: protoObj }
    const standalone = { ok: true }
  `,
  )

  // Asking to unload `shared` without `alias` skips `shared` because `alias` stays hot.
  const partial = await session.unload(["shared", "linkedToHot", "linkedToProto", "standalone"])
  expect(partial.unloaded).toEqual(["standalone"])
  expect([...partial.skipped].sort()).toEqual(["linkedToHot", "linkedToProto", "shared"])

  // Unloading both members of each shared group writes one blob per island.
  const both = await session.unload(["shared", "alias", "view1", "view2", "ab", "pair", "getS", "setS"])
  expect(both.skipped).toEqual([])
  expect(both.keys).toHaveLength(3)

  const restored = runtime.experimental.restore(toBytes(session.save()), { store })
  expect(await evalOk(restored, "shared === alias && (shared.n = 9, alias.n === 9)")).toBe(true)
  expect(await evalOk(restored, "view2.getUint8(0) === 42 && (view1[1] = 7, view2.getUint8(1) === 7)")).toBe(true)
  expect(await evalOk(restored, "setS(55); getS()")).toBe(55)
  // Overwriting one member of an unloaded shared island faults its sibling safely (even switching const -> let).
  await restored.unload(["shared", "alias"])
  await evalOk(restored, "let alias = 0")
  expect(await evalOk(restored, "shared.n")).toBe(9)
  expect(gets.length).toBeGreaterThanOrEqual(4)
})

test("late-declared global reads fault unloaded variables cleanly", async () => {
  const { store } = makeMemoryStore(5)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const readLate = () => lateVal; const typeLate = () => typeof lateVal")
  await evalOk(session, "const lateVal = 'hello-late'")
  await session.unload(["lateVal"])
  expect(await evalOk(session, "typeLate()")).toBe("string")
  await session.unload(["lateVal"])
  expect(await evalOk(session, "readLate()")).toBe("hello-late")
})

test("aborting during an async fault leaves the unloaded cell intact for the next call", async () => {
  const started = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  const blobs = new Map<string, Uint8Array>()
  let count = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k_${++count}`
      blobs.set(k, new Uint8Array(bytes))
      return k
    },
    get: async (key) => {
      started.resolve()
      await release.promise
      return blobs.get(key)!
    },
  }
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const x = 123")
  await session.unload(["x"])

  const controller = new AbortController()
  const p = session.eval("x + 1", { signal: controller.signal })
  await started.promise
  controller.abort("cancelled")
  await expect(p).rejects.toMatchObject({ name: "AbortError", cause: "cancelled" })
  release.resolve()
  await new Promise((r) => setTimeout(r, 10))

  // Cell is still cleanly unloaded and loads properly on the next call.
  expect(session.bindings().find((b) => b.name === "x")?.loaded).toBe(false)
  expect(await evalOk(session, "x + 1")).toBe(124)
})

test("fork/revert snapshots safely share immutable store blobs across independent mutations", async () => {
  const { store } = makeMemoryStore(0)
  const runtime = Runtime.make()
  const s = runtime.experimental.session({ store })
  await evalOk(s, "const arr = [1, 2, 3]")
  await s.unload(["arr"])
  const checkpoint = toBytes(s.save())

  // Fork A mutates `arr`; Fork B still sees the original `[1, 2, 3]`.
  const forkA = runtime.experimental.restore(checkpoint, { store })
  const forkB = runtime.experimental.restore(checkpoint, { store })
  await evalOk(forkA, "arr.push(99)")
  await forkA.unload(["arr"])
  expect(await evalOk(forkA, "arr")).toEqual([1, 2, 3, 99])
  expect(await evalOk(forkB, "arr")).toEqual([1, 2, 3])
})

test("psychoscript/effect supports unload and async store restore", async () => {
  const { store } = makeMemoryStore(5)
  const runtime = EffectRuntime.make()
  const session = runtime.experimental.session({ store })
  await Effect.runPromise(session.eval("const data = [10, 20, 30]"))
  const unloaded = await Effect.runPromise(session.unload())
  expect(unloaded.unloaded).toEqual(["data"])
  const bytes = toBytes(await Effect.runPromise(session.save()))
  const restored = await Effect.runPromise(runtime.experimental.restore(bytes, { store }))
  expect(await Effect.runPromise(restored.eval("data[1]"))).toMatchObject({ ok: true, value: 20 })
})

test("unload throws SuspendError when no store is configured", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(session, "const x = 1")
  await expect(session.unload()).rejects.toThrow(Runtime.SuspendError)
})
test("sync abort inside host call does not livelock a synchronous store fault", async () => {
  const { store, gets } = makeMemoryStore(0)
  const controller = new AbortController()
  const runtime = Runtime.make({
    globals: () => ({
      triggerAbort: Host.fn(() => {
        controller.abort("sync-stop")
        return 1
      }),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const x = 42")
  await session.unload(["x"])
  await expect(session.eval("triggerAbort(); x", { signal: controller.signal })).rejects.toMatchObject({
    name: "AbortError",
    cause: "sync-stop",
  })
  expect(gets).toEqual([])
  expect(session.bindings().find((b) => b.name === "x")?.loaded).toBe(false)
})

test("concurrent host completion does not trigger duplicate async store.get calls", async () => {
  const gate = Promise.withResolvers<void>()
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let getCalls = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k${++seq}`
      blobs.set(k, new Uint8Array(bytes))
      return k
    },
    get: async (key) => {
      getCalls++
      await gate.promise
      return blobs.get(key)!
    },
  }
  const hostDone = Promise.withResolvers<number>()
  const runtime = Runtime.make({
    globals: () => ({
      fast: Host.fn(() => hostDone.promise, { type: "async" }),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const x = { n: 10 }")
  await session.unload(["x"])

  const p = session.eval("const h = fast(); const v = x.n; v + (await h)")
  await new Promise((r) => setTimeout(r, 10))
  // Settle concurrent host call while store.get is still blocked.
  hostDone.resolve(5)
  await new Promise((r) => setTimeout(r, 10))
  gate.resolve()
  expect(await p).toMatchObject({ ok: true, value: 15 })
  expect(getCalls).toBe(1)
})

test("late store.get after timeoutMs does not mutate idle session state", async () => {
  const gate = Promise.withResolvers<void>()
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k${++seq}`
      blobs.set(k, new Uint8Array(bytes))
      return k
    },
    get: async (key) => {
      await gate.promise
      return blobs.get(key)!
    },
  }
  const runtime = Runtime.make({ limits: { timeoutMs: 25 } })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const x = 99")
  await session.unload(["x"])

  expect(await session.eval("x")).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  gate.resolve()
  await new Promise((r) => setTimeout(r, 10))
  expect(session.bindings().find((b) => b.name === "x")?.loaded).toBe(false)
  expect(await evalOk(session, "x")).toBe(99)
})

test("unload skips Promise resolvers and live unsaveable host handles cleanly", async () => {
  const { store } = makeMemoryStore(0)
  const runtime = Runtime.make({
    globals: () => ({
      stream: Host.fn(() => new StreamingResponse(new Response("ok"))),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "let resolveP; const p = new Promise((r) => { resolveP = r }); const res = stream(); const ok = 'yes'; null")
  const out = await session.unload(["resolveP", "res", "ok"])
  expect(out.unloaded).toEqual(["ok"])
  expect([...out.skipped].sort()).toEqual(["res", "resolveP"])
  // Live stream handle was not degraded to LostNative while staying resident.
  expect(await evalOk(session, "await res.text()")).toBe("ok")
  // Resolver still works in memory.
  expect(await evalOk(session, "resolveP(7); await p")).toBe(7)
})

test("unloaded closure over an orphan TDZ cell still works after the cell is later initialized", async () => {
  const { store } = makeMemoryStore(0)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "let escaped")
  await session.eval("escaped = () => laterInit; let laterInit = (() => { throw 'boom' })()")
  const out = await session.unload(["escaped"])
  expect(out.unloaded).toEqual(["escaped"])
  // Promote orphan to live binding while `escaped` is unloaded.
  await evalOk(session, "let laterInit = 777")
  expect(await evalOk(session, "escaped()")).toBe(777)
})
test("zero-capture functions unload as separate islands without pinning each other via EMPTY_CELLS", async () => {
  const { store } = makeMemoryStore(0)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const f1 = () => 1; const f2 = () => 2; const hot = () => 3")
  const out = await session.unload(["f1", "f2"])
  expect(out.skipped).toEqual([])
  expect([...out.unloaded].sort()).toEqual(["f1", "f2"])
  expect(out.keys).toHaveLength(2)
  expect(await evalOk(session, "f1() + f2() + hot()")).toBe(6)
})

test("corrupted store blob rejects with SnapshotError instead of leaking into guest try/catch", async () => {
  const store: Runtime.SessionStore = {
    put: () => "bad-key",
    get: () => new TextEncoder().encode("not-valid-json{"),
  }
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const secret = 123")
  await session.unload(["secret"])
  await expect(session.eval("try { return secret } catch (e) { return e.message }")).rejects.toThrow(SnapshotError)
})

test("session.program supports mid-cell suspend and resume across durable host calls and chained restarts", async () => {
  const started = Promise.withResolvers<string>()
  const gate1 = Promise.withResolvers<number>()
  const started2 = Promise.withResolvers<void>()
  const gate2 = Promise.withResolvers<number>()
  const makeRt = () =>
    Runtime.make({
      globals: (run) => ({
        step1: Host.durableFn<{ ticket: string }>({
          start: (args) => {
            const label = String(args[0])
            run.metadata = { seen: label }
            started.resolve(label)
            return { ticket: label }
          },
          wait: async (data) => {
            const v = await gate1.promise
            return `${data.ticket}:${v}`
          },
          cancel: () => {},
        }),
        step2: Host.fn(
          async (args) => {
            started2.resolve()
            return (args[0] as number) + (await gate2.promise)
          },
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session()
  await evalOk(s1, "const base = 10")

  const cell = s1.program(
    `
      console.log("before-1")
      let early = base + 5
      const a = await step1(inputs.tag)
      console.log("between")
      const b = await step2(early)
      return { a, b, tag: inputs.tag }
    `,
    { bindings: { inputs: { tag: "job" } } },
  )
  const run1 = cell.run()
  expect(await started.promise).toBe("job")
  const susp1 = await cell.suspend()
  expect(susp1.ok).toBe("suspended")
  expect(await run1).toEqual(susp1)
  if (susp1.ok !== "suspended") throw new Error("expected suspended")
  expect(susp1.state.header.session?.suspended).toBe(true)

  // Detached pre-handoff session refuses further operations.
  expect(() => s1.save()).toThrow(Runtime.SuspendError)
  await expect(s1.eval("1")).rejects.toThrow("suspended")

  // Idle restore rejects suspended snapshots; resume rejects idle snapshots.
  const rt2 = makeRt()
  expect(() => rt2.experimental.restore(toBytes(susp1.state))).toThrow(SnapshotError)
  const idleSnap = rt2.experimental.session().save()
  expect(() => rt2.experimental.resume(toBytes(idleSnap))).toThrow(SnapshotError)

  // Resume #1 -> finish step1 -> hit step2 -> suspend a second time.
  const r2 = rt2.experimental.resume(toBytes(susp1.state))
  expect(() => r2.session.save()).toThrow(Runtime.SuspendError)
  const run2 = r2.program.run()
  gate1.resolve(7)
  await started2.promise
  const susp2 = await r2.program.suspend()
  expect(susp2.ok).toBe("suspended")
  expect(await run2).toEqual(susp2)
  if (susp2.ok !== "suspended") throw new Error("expected second suspend")

  // Resume #2 -> complete cell -> verify logs, metadata, inputs cleanup, and subsequent eval + save.
  const rt3 = makeRt()
  const r3 = rt3.experimental.resume(toBytes(susp2.state))
  gate2.resolve(27)
  const done = await r3.program.run()
  expect(done.ok).toBe(true)
  if (done.ok !== true) throw new Error("expected ok")
  expect(done.value).toEqual({ a: "job:7", b: 42, tag: "job" })
  expect(done.logs).toEqual(["before-1", "between"])
  expect(done.metadata).toEqual({ seen: "job" })

  // Per-cell `inputs` were cleaned up on finish, and all bindings from before & during the cell persist.
  expect(await evalOk(r3.session, "[typeof inputs, base, early, a, b]")).toEqual(["undefined", 10, 15, "job:7", 42])
  const savedIdle = r3.session.save()
  expect(savedIdle.header.session?.suspended).toBeUndefined()
  const restoredIdle = rt3.experimental.restore(toBytes(savedIdle))
  expect(await evalOk(restoredIdle, "[base, early, a, b]")).toEqual([10, 15, "job:7", 42])
})

test("mid-cell suspend preserves orphan TDZ adoption and const/let redeclaration rollback on throw", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: (key) => blobs.get(key)!,
  }
  let entered = Promise.withResolvers<void>()
  let gate = Promise.withResolvers<number>()
  const makeRt = () =>
    Runtime.make({
      globals: () => ({
        wait: Host.fn(
          async () => {
            entered.resolve()
            return await gate.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session({ store })
  // Create an orphan TDZ cell captured by readLate, plus a const binding unloaded to store.
  const first = await s1.eval(`
    function readLate() { return late }
    throw new Error("boom")
    let late = 99
  `)
  expect(first.ok).toBe(false)
  await evalOk(s1, "const cold = { n: 1 }")
  await evalOk(s1, "const hot = 5")
  await s1.unload(["cold"])

  // Suspend mid-await while adopting `late` (orphan), rekind-ing unloaded `cold` and loaded `hot`.
  const p = s1.program(`
    let partial = 1
    let late = await wait()
    let cold = { n: 2 }
    let hot = 6
  `)
  const runP = p.run()
  await entered.promise
  const susp = await p.suspend()
  expect(susp.ok).toBe("suspended")
  await runP
  if (susp.ok !== "suspended") throw new Error("expected suspended")

  // Branch A: resume and throw -> `late` returns to orphans, `cold` & `hot` roll back to const, `partial` persists.
  entered = Promise.withResolvers<void>()
  gate = Promise.withResolvers<number>()
  const rtA = makeRt()
  const resA = rtA.experimental.resume(toBytes(susp.state), { store })
  gate.reject(new Error("fail-after-resume"))
  const outA = await resA.program.run()
  expect(outA.ok).toBe(false)
  expect(await evalOk(resA.session, "partial")).toBe(1)
  expect((await resA.session.eval("readLate()")).ok).toBe(false)
  expect((await resA.session.eval("cold = 0")).ok).toBe(false)
  expect((await resA.session.eval("hot = 0")).ok).toBe(false)
  expect(await evalOk(resA.session, "cold.n")).toBe(1)

  // Branch B: resume same snapshot and succeed -> `readLate()` reads the adopted cell value!
  entered = Promise.withResolvers<void>()
  gate = Promise.withResolvers<number>()
  const rtB = makeRt()
  const resB = rtB.experimental.resume(toBytes(susp.state), { store })
  gate.resolve(77)
  const outB = await resB.program.run()
  expect(outB.ok).toBe(true)
  expect(await evalOk(resB.session, "[readLate(), cold.n, hot]")).toEqual([77, 2, 6])
})

test("mid-cell suspend works while awaiting an async SessionStore.get fault", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let faultStarted = Promise.withResolvers<void>()
  let faultGate = Promise.withResolvers<void>()
  let holdFault = true
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      if (holdFault) {
        faultStarted.resolve()
        await faultGate.promise
      }
      return blobs.get(key)!
    },
  }
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(s, 'const big = "hello-world"')
  await s.unload(["big"])

  const p = s.program("const len = big.length; return len")
  const runP = p.run()
  await faultStarted.promise
  const susp = await p.suspend()
  expect(susp.ok).toBe("suspended")
  await runP
  // Release stale fault on the detached session — must not throw or corrupt anything.
  faultGate.resolve()
  if (susp.ok !== "suspended") throw new Error("expected suspended")

  holdFault = false
  const resumed = rt.experimental.resume(toBytes(susp.state), { store })
  const out = await resumed.program.run()
  expect(out).toMatchObject({ ok: true, value: 11 })
  expect(await evalOk(resumed.session, "len")).toBe(11)
})

test("session.program rejects suspend during a non-idempotent call and lets it finish", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<string>()
  const rt = Runtime.make({
    globals: () => ({
      sideEffect: Host.fn(
        async () => {
          started.resolve()
          return await gate.promise
        },
        { type: "async" },
      ),
    }),
  })
  const s = rt.experimental.session()
  const p = s.program("const r = await sideEffect(); return r")
  const runP = p.run()
  await started.promise
  await expect(p.suspend()).rejects.toThrow(Runtime.SuspendError)
  gate.resolve("done")
  expect(await runP).toMatchObject({ ok: true, value: "done" })
  expect(await evalOk(s, "r")).toBe("done")
})

test("psychoscript/effect supports session.program suspend and experimental.resume", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  const makeRt = () =>
    EffectRuntime.make({
      globals: () => ({
        fetchNum: EffectHost.fn(
          () =>
            Effect.promise(async () => {
              started.resolve()
              return await gate.promise
            }),
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session()
  await Effect.runPromise(s1.eval("const k = 3"))
  const prog = s1.program("const v = k * (await fetchNum()); return v")
  const running = Effect.runPromise(prog.run())
  await started.promise
  const suspended = await Effect.runPromise(prog.suspend())
  expect(suspended.ok).toBe("suspended")
  await running
  if (suspended.ok !== "suspended") throw new Error("expected suspended")

  const rt2 = makeRt()
  const resumed = await Effect.runPromise(rt2.experimental.resume(toBytes(suspended.state)))
  gate.resolve(14)
  const ended = await Effect.runPromise(resumed.program.run())
  expect(ended).toMatchObject({ ok: true, value: 42 })
  const check = await Effect.runPromise(resumed.session.eval("v"))
  expect(check).toMatchObject({ ok: true, value: 42 })
})

test("idle session restore allows added, updated, and unused removed host globals", async () => {
  const r1 = Runtime.make({
    globals: () => ({
      keep: Host.fn(() => "v1"),
      oldFn: Host.fn(() => 99),
      oldObj: { nested: Host.fn(() => "gone") },
      oldPrim: "v1",
      oldNs: Host.namespace({ keys: () => ["ping"], resolve: () => Host.fn(() => "pong") }),
      Math: { custom: true },
      ver: "1.0",
    }),
  })
  const s1 = r1.experimental.session({ bindings: { keptBinding: "ok", becomesHost: "from-binding" } })
  expect(await evalOk(s1, "const count = 5; [keep(), oldFn(), oldPrim, oldNs.ping(), Math.custom, ver, becomesHost]")).toEqual([
    "v1",
    99,
    "v1",
    "pong",
    true,
    "1.0",
    "from-binding",
  ])
  const snap1 = toBytes(s1.save())

  // Original session keeps its own host globals intact after save().
  expect(await evalOk(s1, "[oldFn(), Math.custom]")).toEqual([99, true])

  const r2 = Runtime.make({
    globals: () => ({
      keep: Host.fn(() => "v2"),
      added: Host.fn(([n]) => Number(n) * 3),
      addedNs: Host.namespace({ keys: () => ["hi"], resolve: () => Host.fn(() => "hello") }),
      ver: "2.0",
      becomesHost: "from-host",
    }),
  })
  const s2 = r2.experimental.restore(snap1)
  expect(
    await evalOk(
      s2,
      `[count, keep(), added(7), addedNs.hi(), ver, keptBinding, becomesHost, Math.max(2, 9), typeof oldFn, typeof oldObj, typeof oldPrim, typeof oldNs]`,
    ),
  ).toEqual([5, "v2", 21, "hello", "2.0", "ok", "from-host", 9, "undefined", "undefined", "undefined", "undefined"])

  // Re-saving under r2 and restoring into r3 with 'added' removed also succeeds.
  const r3 = Runtime.make({ globals: () => ({ keep: Host.fn(() => "v3") }) })
  const s3 = r3.experimental.restore(toBytes(s2.save()))
  expect(await evalOk(s3, "[count, keep(), keptBinding, typeof added, typeof addedNs]")).toEqual([
    5,
    "v3",
    "ok",
    "undefined",
    "undefined",
  ])
})

test("idle session restore rejects missing referenced, mutated, or snapshot-hooked host globals", async () => {
  // Direct reference to removed host function.
  const rWithFn = Runtime.make({ globals: () => ({ oldFn: Host.fn(() => 1) }) })
  const rEmpty = Runtime.make()
  const sRef = rWithFn.experimental.session()
  await evalOk(sRef, "const saved = oldFn; const count = 5")
  expect(() => rEmpty.experimental.restore(toBytes(sRef.save()))).toThrow(SnapshotError)

  // Closure mentioning removed host global by name restores; throws ReferenceError only if called.
  const sClosure = rWithFn.experimental.session()
  await evalOk(sClosure, "const ask = () => oldFn(); const count = 5")
  const rClosure = rEmpty.experimental.restore(toBytes(sClosure.save()))
  expect(await evalOk(rClosure, "count")).toBe(5)
  expect(await rClosure.eval("ask()")).toMatchObject({
    ok: false,
    error: { kind: "ExecutionFailure", message: expect.stringContaining("ReferenceError") },
  })

  // Direct HostNamespace reference restores and throws TypeError when called after removal.
  const rWithNs = Runtime.make({
    globals: () => ({ tools: Host.namespace({ keys: () => ["a"], resolve: () => Host.fn(() => 1) }) }),
  })
  const sNs = rWithNs.experimental.session()
  await evalOk(sNs, "const savedTools = tools")
  const rNs = rEmpty.experimental.restore(toBytes(sNs.save()))
  expect(await rNs.eval("savedTools.a()")).toMatchObject({
    ok: false,
    error: { kind: "ExecutionFailure", message: expect.stringContaining("TypeError") },
  })

  // Mutated host object removed in restoring runtime rejects with SnapshotError.
  const rWithObj = Runtime.make({ globals: () => ({ cfg: { a: 1 } }) })
  const sMut = rWithObj.experimental.session()
  await evalOk(sMut, "cfg.a = 2")
  expect(() => rEmpty.experimental.restore(toBytes(sMut.save()))).toThrow(SnapshotError)

  // HostValue whose owner lost snapshot hooks rejects with SnapshotError.
  const makeHandle = (value: number) => ({ read: () => value })
  const rWithHooks = Runtime.make({
    globals: () => ({
      open: Host.fn(([n]) => makeHandle(Number(n)), {
        snapshot: {
          encode: (h) => ({ value: (h as { read: () => number }).read() }),
          decode: (d) => makeHandle((d as { value: number }).value),
        },
      }),
    }),
  })
  const rNoHooks = Runtime.make({
    globals: () => ({ open: Host.fn(([n]) => makeHandle(Number(n))) }),
  })
  const sHook = rWithHooks.experimental.session()
  await evalOk(sHook, "const h = open(7)")
  expect(() => rNoHooks.experimental.restore(toBytes(sHook.save()))).toThrow(SnapshotError)
})

test("unloaded islands fault in across host changes and reject missing referenced host globals", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const key = `b${++seq}`
      blobs.set(key, bytes)
      return key
    },
    get: (key) => blobs.get(key)!,
  }

  const r1 = Runtime.make({ globals: () => ({ oldFn: Host.fn(() => 123) }) })
  const s1 = r1.experimental.session({ store })
  await evalOk(s1, "const healthy = { v: 10 }; const ref = oldFn")
  const unloaded = await s1.unload(["healthy", "ref"])
  expect([...unloaded.unloaded].sort()).toEqual(["healthy", "ref"])
  const saved = toBytes(s1.save())

  const r2 = Runtime.make({ globals: () => ({ newFn: Host.fn(() => 456) }) })
  const s2 = r2.experimental.restore(saved, { store })
  expect(await evalOk(s2, "[healthy.v, newFn()]")).toEqual([10, 456])

  // Faulting in the island referencing removed oldFn throws SnapshotError, bypassing guest try/catch.
  await expect(s2.eval("try { return ref() } catch (e) { return e.message }")).rejects.toThrow(SnapshotError)

  // Non-string raw.hosts in island blob is still rejected.
  const healthyKey = s1.bindings().find((b) => b.name === "healthy")!.storeKey!
  const tampered = JSON.parse(new TextDecoder().decode(blobs.get(healthyKey)!)) as { hosts: unknown }
  tampered.hosts = 42
  blobs.set(healthyKey, new TextEncoder().encode(JSON.stringify(tampered)))
  const s3 = r2.experimental.restore(saved, { store })
  await expect(s3.eval("healthy.v")).rejects.toThrow(SnapshotError)
})

test("mid-cell experimental.resume stays strict on host globals", async () => {
  const started = Promise.withResolvers<void>()
  const makePark = () =>
    Host.fn(
      () => {
        started.resolve()
        return new Promise(() => {})
      },
      { type: "async", idempotent: true },
    )
  const r1 = Runtime.make({ globals: () => ({ park: makePark() }) })
  const r2 = Runtime.make({ globals: () => ({ park: makePark(), extra: Host.fn(() => 1) }) })
  const s1 = r1.experimental.session()
  const prog = s1.program("return await park()")
  const running = prog.run()
  await started.promise
  const suspended = await prog.suspend()
  await running
  expect(suspended.ok).toBe("suspended")
  if (suspended.ok !== "suspended") throw new Error("expected suspended")
  expect(() => r2.experimental.resume(toBytes(suspended.state))).toThrow(SnapshotError)
})