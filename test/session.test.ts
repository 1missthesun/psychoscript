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

test("redeclarations isolate let/const/class in fresh cells, share var/function cells, and keep same-cell duplicates strict", async () => {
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
  // Bare reassignment still mutates the shared cell seen by earlier closures.
  await evalOk(session, "n = 7; v = 9")
  expect(await evalOk(session, "read()()")).toEqual([7, 2, 9, 4, 5, 5])
  // Self-referencing lexical redeclaration hits TDZ on the fresh cell and rolls back to the prior binding.
  expect(await session.eval("let n = n + 1")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot access 'n' before initialization") },
  })
  expect(await evalOk(session, "n")).toBe(7)
  // var and function reuse the existing live cell; let, const, and class allocate fresh cells.
  expect(
    await evalOk(
      session,
      `
    let n = 8; const k = 10; var v = 11
    function f() { return 12 }
    class C { value() { return 13 } }
    [read()(), [n, k, v, f(), new C().value()]]
  `,
    ),
  ).toEqual([
    [7, 2, 11, 12, 5, 5],
    [8, 10, 11, 12, 13],
  ])
  expect(await session.eval("k = 99")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  // Same-cell duplicate declarations remain strict ParseErrors.
  expect(await session.eval("let n; let n")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("let z = 1; const z = 2")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("const w = 1; var w = 2")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("   ")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  // Failed cross-cell redeclaration rolls back to the previous const binding.
  expect(await session.eval("var k = (() => { throw 'boom' })()")).toMatchObject({ ok: false })
  expect(await evalOk(session, "k")).toBe(10)
  expect(await session.eval("k = 50")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  // Cross-kind const -> var allocates a fresh cell (earlier const closure keeps 2); var <-> function shares its cell.
  expect(await evalOk(session, "var k = 99; k = 100; [k, read()()[1]]")).toEqual([100, 2])
  expect(await evalOk(session, "const k = 10; k")).toBe(10)
  expect(await session.eval("k = 11")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  expect(await evalOk(session, "var k; const readVarK = () => k; k = 12; [k, read()()[1], readVarK()]")).toEqual([12, 2, 12])
  expect(await evalOk(session, "function k() { return 77 }; [k(), typeof read()()[1], typeof readVarK(), readVarK()()]")).toEqual([
    77,
    "number",
    "function",
    77,
  ])
  expect(await evalOk(session, "let k = 88; const v = 22; [k, v]")).toEqual([88, 22])
  expect(await session.eval("v = 23")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'v'") },
  })
  expect(await evalOk(session, "let C = 123; C")).toBe(123)
  expect(await evalOk(session, "class C { value() { return 456 } }; new C().value()")).toBe(456)
})

test("top-level session declarations cannot shadow host globals; local shadowing stays allowed", async () => {
  const rt = Runtime.make({
    globals: () => ({
      tools: Host.namespace({ keys: () => ["ping"], resolve: () => Host.fn(() => "pong") }),
      fetch: Host.fn(() => "fetched"),
    }),
  })
  const session = rt.experimental.session()
  await evalOk(session, "const keep = 1")
  for (const code of ["const tools = 1", "let fetch = 2", "var tools = 3", "function fetch() {}", "class tools {}"]) {
    expect(await session.eval(code)).toMatchObject({
      ok: false,
      error: { kind: "ParseError", message: expect.stringContaining("host global") },
    })
  }
  // Rejected cell must not partially rekind earlier declarations in the same script.
  expect(await session.eval("var keep = 2; const tools = 1")).toMatchObject({
    ok: false,
    error: { kind: "ParseError" },
  })
  expect(await session.eval("keep = 9")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'keep'") },
  })
  // Host globals remain intact and local shadowing inside functions/blocks still works.
  expect(await evalOk(session, "function f(tools) { return tools } { const fetch = 5; return [f(4), fetch, tools.ping()] }")).toEqual([
    4,
    5,
    "pong",
  ])
  expect(await evalOk(session, "[tools.ping(), fetch()]")).toEqual(["pong", "fetched"])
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
  expect(await evalOk(restored3, "[fConst(), tax, (tax = 4, fConst()), tax]")).toEqual([1, 3, 1, 4])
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
  // Cross-kind orphan recovery: failed const cell is adopted by a later var declaration and stays linked to earlier closures.
  const cross = runtime.experimental.session()
  expect(await cross.eval("function getLater() { return later }; const later = (() => { throw 'failed' })()")).toMatchObject({
    ok: false,
  })
  expect(await evalOk(cross, "var later; [later, getLater()]")).toEqual([null, null])
  expect(await evalOk(cross, "later = 42; getLater()")).toBe(42)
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
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ bindings: { x: "session" } })
  expect(await evalOk(session, "x", { bindings: { x: "call" } })).toBe("call")
  expect(await evalOk(session, "x")).toBe("session")

  // Also temporarily shadows prior top-level declarations without breaking lexical closures or save/restore.
  await evalOk(session, "const inputs = [1, 2]; const readDeclared = () => inputs")
  expect(await evalOk(session, "const readBound = () => inputs.cmd; [inputs.cmd, readDeclared()]", { bindings: { inputs: { cmd: "ls" } } })).toEqual([
    "ls",
    [1, 2],
  ])
  expect(await session.eval("const inputs = 9", { bindings: { inputs: { cmd: "ls" } } })).toMatchObject({
    ok: false,
    error: { kind: "ParseError", message: expect.stringContaining("cell binding") },
  })
  expect(await evalOk(session, "inputs")).toEqual([1, 2])
  const restored = runtime.experimental.restore(toBytes(session.save()))
  expect(await evalOk(restored, "inputs")).toEqual([1, 2])
  expect(await evalOk(restored, "readBound()", { bindings: { inputs: { cmd: "pwd" } } })).toBe("pwd")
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

  // Save and unload while running are rejected; aborting a running cell keeps prior state and cancels its wait.
  const controller = new AbortController()
  const pending = session.eval("n++; let never = await wait()", { signal: controller.signal })
  await started.promise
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

test("restore rejects a session cell placed in a saved frame's registers", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(session, "let x = 4242; function* g(n) { yield n } const it = g(7); it.next()")
  const snap = fromBytes(toBytes(session.save())) as {
    records: Array<{ t: string; f: Array<unknown>; v: Array<unknown> }>
  }
  const cell = snap.records.findIndex((record) => record.t === "Cell" && record.f[0] === 4242)
  const regs = snap.records.find((record) => record.t === "Frame")!.f[4] as [string, number]
  snap.records[regs[1]]!.v[0] = ["r", cell]
  expect(() => Runtime.make().experimental.restore(snap as never)).toThrow("session cell cannot appear inside a frame register")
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

test("bindings() is bounded and never invokes getters", async () => {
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
    { name: "label", kind: "let", type: "string", sizeHint: 5, preview: '"hello"', cellId: "cell-1", lastCell: 1, lastUsedCell: 1, loaded: true },
    { name: "items", kind: "const", type: "object", sizeHint: 2, preview: "[Array]", cellId: "cell-1", lastCell: 1, lastUsedCell: 1, loaded: true },
    { name: "o", kind: "const", type: "object", sizeHint: 1, preview: "[Object]", cellId: "cell-1", lastCell: 1, lastUsedCell: 1, loaded: true },
    { name: "buf", kind: "const", type: "object", sizeHint: 12, preview: "[Uint8Array]", cellId: "cell-1", lastCell: 1, lastUsedCell: 1, loaded: true },
    { name: "large", kind: "const", type: "string", sizeHint: 200, preview: `"${"x".repeat(80)}"…`, cellId: "cell-1", lastCell: 1, lastUsedCell: 1, loaded: true },
  ])
})

test("bindings() sizeHint counts nested values and estimates big ones from a sample", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    const nested = { rows: ["ab", { s: "cde" }] }; nested.rows.push(nested.rows[1])
    const wide = { rows: Array.from({ length: 10000 }, () => ({ s: "x".repeat(100) })) }
  `,
  )
  expect(session.bindings().map((b) => [b.name, b.sizeHint])).toEqual([
    ["nested", 10],
    ["wide", 1 + 10000 + 10000 * 101],
  ])
})

test("bindings report the last cell that read or wrote each one, through closures and typeof too", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(session, "let a = 1; let b = 2; let c = 3; const readA = () => a")
  await evalOk(session, "readA()")
  await evalOk(session, "typeof b")
  // Naming `c` in code that doesn't run bumps `lastCell` but isn't a use.
  await evalOk(session, "if (false) c")
  const used = (s: Runtime.Session) => Object.fromEntries(s.bindings().map((item) => [item.name, item.lastUsedCell]))
  expect(used(session)).toEqual({ a: 2, b: 3, c: 1, readA: 2 })
  expect(used(Runtime.make().experimental.restore(session.save()))).toEqual({ a: 2, b: 3, c: 1, readA: 2 })
})

test("lastUsedCell keeps a later cell's use when an earlier cell reads the binding after it", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  const session = Runtime.make({
    globals: () => ({
      wait: Host.fn(
        () => {
          started.resolve()
          return gate.promise
        },
        { type: "async" },
      ),
    }),
  }).experimental.session()
  await evalOk(session, "let x = 1")
  const older = session.program("await wait(); x").run()
  await started.promise
  await evalOk(session, "x")
  gate.resolve(0)
  expect(await older).toMatchObject({ ok: true, value: 1 })
  expect(session.bindings().find((item) => item.name === "x")?.lastUsedCell).toBe(3)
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

test("arrays don't pin each other through their shared element attributes", async () => {
  const { store } = makeMemoryStore(0)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const cold = [{ x: 1 }]; const hot = [2]; const a = { s: {} }; const b = { s: a.s }")
  expect(await session.unload(["cold", "a"])).toMatchObject({ unloaded: ["cold"], skipped: ["a"] })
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

test("trim unloads an idle big group and keeps the one the last cell used", async () => {
  const session = Runtime.make().experimental.session({ store: makeMemoryStore().store })
  await evalOk(session, "const old = 'a'.repeat(20000)")
  await evalOk(session, "const fresh = 'b'.repeat(20000)")
  expect((await session.trim()).unloaded.map((group) => group.names)).toEqual([["old"]])
})

test("trim keeps an idle group smaller than minBytes", async () => {
  const session = Runtime.make().experimental.session({ store: makeMemoryStore().store })
  await evalOk(session, "const small = 'a'.repeat(1000)")
  await evalOk(session, "null")
  expect((await session.trim()).unloaded).toEqual([])
})

test("trim with all unloads small and just-used groups too", async () => {
  const session = EffectRuntime.make().experimental.session({ store: makeMemoryStore().store })
  await Effect.runPromise(session.eval("const small = 1; const big = 'b'.repeat(20000)"))
  const result = await Effect.runPromise(session.trim({ all: true }))
  expect(result.unloaded.map((group) => group.names)).toEqual([["small"], ["big"]])
})

test("trim keeps a group shared with a just-used binding until that binding is idle too", async () => {
  const session = Runtime.make().experimental.session({ store: makeMemoryStore().store })
  await evalOk(session, "const rows = Array.from({ length: 2000 }, (_, i) => ({ i }))")
  await evalOk(session, "const first = rows[0]")
  await evalOk(session, "first")
  expect(await session.trim()).toMatchObject({ unloaded: [], skipped: [{ names: ["rows"], sharedWith: ["first"] }] })
  expect((await session.trim()).skipped).toEqual([])
  await evalOk(session, "null")
  expect((await session.trim()).unloaded.map((group) => group.names)).toEqual([["rows", "first"]])
})

test("trim reports unloaded bytes and the reloads since the last trim", async () => {
  const session = Runtime.make().experimental.session({ store: makeMemoryStore().store })
  await evalOk(session, "const big = 'b'.repeat(20000)")
  await evalOk(session, "null")
  expect((await session.trim()).unloaded[0]!.bytes).toBeGreaterThan(20000)
  await evalOk(session, "big.length")
  expect(await session.trim()).toMatchObject({ unloaded: [], reloads: 1 })
})

test("an element written to a host global array by index survives save and restore", async () => {
  const runtime = Runtime.make({ globals: () => ({ seed: [1] }) })
  const session = runtime.experimental.session()
  await evalOk(session, "seed[0] = 7; seed[1] = 8")
  const restored = runtime.experimental.restore(toBytes(session.save()))
  expect(await evalOk(restored, "seed")).toEqual([7, 8])
})

test("a write inside an object in a host global array survives save and restore", async () => {
  const runtime = Runtime.make({ globals: () => ({ seed: [{ n: 1 }] }) })
  const session = runtime.experimental.session()
  await evalOk(session, "seed[0].n = 7")
  const restored = runtime.experimental.restore(toBytes(session.save()))
  expect(await evalOk(restored, "seed[0].n")).toBe(7)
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

test("concurrent cells interleave across await, share bindings, and isolate logs, runId, keys, and per-cell bindings", async () => {
  const gateA = Promise.withResolvers<string>()
  const gateB = Promise.withResolvers<string>()
  const seen: Array<{ readonly key: string; readonly runId: string; readonly label: string }> = []
  const rt = Runtime.make({
    globals: (run) => ({
      who: Host.fn(() => run.id),
      waitFor: Host.fn(
        async ([label], call) => {
          seen.push({ key: call.key, runId: run.id, label: String(label) })
          return label === "A" ? await gateA.promise : await gateB.promise
        },
        { type: "async" },
      ),
    }),
  })
  const session = rt.experimental.session({ runId: "base", bindings: { shared: "from-session" } })
  await evalOk(session, "function readInput() { return inputs.name }")

  const cellA = session.eval(
    `
    console.log("A:start:" + inputs.name + ":" + who());
    const a = await waitFor("A");
    console.log("A:end:" + readInput() + ":" + who());
    return { a, input: inputs.name, shared, who: who() };
  `,
    { runId: "run-A", bindings: { inputs: { name: "alpha" } } },
  )
  const cellB = session.eval(
    `
    console.log("B:start:" + inputs.name + ":" + who());
    const b = await waitFor("B");
    console.log("B:end:" + readInput() + ":" + who());
    return { b, input: inputs.name, shared, who: who() };
  `,
    { runId: "run-B", bindings: { inputs: { name: "beta" }, shared: "from-B" } },
  )

  // Let B finish before A.
  gateB.resolve("done-B")
  const resB = await cellB
  expect(resB).toMatchObject({
    ok: true,
    value: { b: "done-B", input: "beta", shared: "from-B", who: "run-B" },
    logs: ["B:start:beta:run-B", "B:end:beta:run-B"],
  })
  // Session is still busy while A is running.
  expect(() => session.save()).toThrow(Runtime.SuspendError)

  gateA.resolve("done-A")
  const resA = await cellA
  expect(resA).toMatchObject({
    ok: true,
    value: { a: "done-A", input: "alpha", shared: "from-session", who: "run-A" },
    logs: ["A:start:alpha:run-A", "A:end:alpha:run-A"],
  })

  expect(seen).toEqual([
    { key: "run-A:1", runId: "run-A", label: "A" },
    { key: "run-B:1", runId: "run-B", label: "B" },
  ])
  // Both cells' declarations persist and temporary bindings are cleaned up.
  expect(await evalOk(session, "[a, b, shared, typeof inputs, who()]")).toEqual([
    "done-A",
    "done-B",
    "from-session",
    "undefined",
    "base",
  ])
  const restored = rt.experimental.restore(toBytes(session.save()))
  expect(await evalOk(restored, "[a, b]")).toEqual(["done-A", "done-B"])
})

test("concurrent cell abort and timeout affect only the targeted cell", async () => {
  const startedA = Promise.withResolvers<void>()
  const startedB = Promise.withResolvers<void>()
  const gateA = Promise.withResolvers<string>()
  let abortedA = false
  let abortedB = false
  const rt = Runtime.make({
    globals: () => ({
      park: Host.fn(
        ([which], call) => {
          if (which === "A") {
            startedA.resolve()
            call.signal.addEventListener("abort", () => {
              abortedA = true
            })
            return gateA.promise
          }
          startedB.resolve()
          call.signal.addEventListener("abort", () => {
            abortedB = true
          })
          return new Promise(() => {})
        },
        { type: "async" },
      ),
    }),
  })
  const s = rt.experimental.session()
  const ctrlB = new AbortController()
  const runA = s.eval('const a = await park("A"); return a')
  const runB = s.eval('const b = await park("B"); return b', { signal: ctrlB.signal })
  await Promise.all([startedA.promise, startedB.promise])

  ctrlB.abort("cancel-b")
  await expect(runB).rejects.toMatchObject({ name: "AbortError", cause: "cancel-b" })
  expect(abortedB).toBe(true)
  expect(abortedA).toBe(false)

  gateA.resolve("still-alive")
  expect(await runA).toMatchObject({ ok: true, value: "still-alive" })
  expect(await evalOk(s, "[a, typeof b]")).toEqual(["still-alive", "undefined"])

  // Per-cell timeout: slow cell times out while fast sibling finishes cleanly.
  const startedSlow = Promise.withResolvers<void>()
  const rtTimeout = Runtime.make({
    limits: { timeoutMs: 60 },
    globals: () => ({
      slow: Host.fn(
        () => {
          startedSlow.resolve()
          return new Promise(() => {})
        },
        { type: "async" },
      ),
    }),
  })
  const st = rtTimeout.experimental.session()
  const slowCell = st.eval("const s = await slow(); return s")
  await startedSlow.promise
  expect(await evalOk(st, "const fast = 7; fast")).toBe(7)
  expect(await slowCell).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  expect(await evalOk(st, "[fast, typeof s]")).toEqual([7, "undefined"])
})

test("concurrent cell TDZ gives a clear error when reading or writing another running cell's uninitialized binding", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  const gateOther = Promise.withResolvers<void>()
  const rt = Runtime.make({
    globals: () => ({
      slow: Host.fn(
        () => {
          started.resolve()
          return gate.promise
        },
        { type: "async" },
      ),
      other: Host.fn(() => gateOther.promise, { type: "async" }),
    }),
  })
  const s = rt.experimental.session()
  await evalOk(s, "const lateRead = () => x")

  const cellA = s.eval("const x = await slow(); var z = 99; return x")
  await started.promise

  // Direct read, assignment, and late-bound closure all report the running-cell TDZ error.
  expect(await s.eval("x")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("another running cell declared it") },
  })
  expect(await s.eval("x = 1")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("another running cell declared it") },
  })
  expect(await s.eval("lateRead()")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("another running cell declared it") },
  })
  // Defining a closure capturing x without calling it succeeds (runtime TDZ, no false positive).
  await evalOk(s, "const readLater = () => x")
  // var is hoisted to undefined per normal JS semantics.
  expect(await evalOk(s, "typeof z")).toBe("undefined")

  // A sibling that awaits until after Cell A finishes reads the initialized x.
  const waiter = s.eval("await other(); return x")
  gate.resolve(42)
  expect(await cellA).toMatchObject({ ok: true, value: 42 })
  gateOther.resolve()
  expect(await waiter).toMatchObject({ ok: true, value: 42 })
  expect(await evalOk(s, "[readLater(), lateRead(), z]")).toEqual([42, 42, 99])
})

test("cross-cell promise resolution preserves each cell's own logs and bindings", async () => {
  const rt = Runtime.make({
    globals: () => ({
      tick: Host.fn(async () => undefined, { type: "async" }),
    }),
  })
  const s = rt.experimental.session()
  await evalOk(s, "let wake; const ready = new Promise((r) => { wake = r })")

  const cellA = s.eval('await tick(); const v = await ready; console.log("A:" + tag + ":" + v); return v', {
    bindings: { tag: "alpha" },
  })
  const cellB = s.eval('await tick(); wake(123); console.log("B:" + tag); return "ok"', {
    bindings: { tag: "beta" },
  })
  const [resA, resB] = await Promise.all([cellA, cellB])
  expect(resA).toMatchObject({ ok: true, value: 123, logs: ["A:alpha:123"] })
  expect(resB).toMatchObject({ ok: true, value: "ok", logs: ["B:beta"] })
})

test("concurrent fault-in of the same unloaded island deduplicates store.get calls", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let gets = 0
  const gate = Promise.withResolvers<void>()
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      gets++
      await gate.promise
      return blobs.get(key)!
    },
  }
  const s = Runtime.make().experimental.session({ store })
  await evalOk(s, "const big = [1, 2, 3, 4]")
  await s.unload(["big"])

  const p1 = s.eval("big.length")
  const p2 = s.eval("big[3]")
  await Promise.resolve()
  gate.resolve()
  expect(await p1).toMatchObject({ ok: true, value: 4 })
  expect(await p2).toMatchObject({ ok: true, value: 4 })
  expect(gets).toBe(1)
})

test("multi-cell session.suspend and experimental.resume preserve logs, bindings, runIds, and per-fiber Effect services", async () => {
  const startedA = Promise.withResolvers<void>()
  const startedB = Promise.withResolvers<void>()
  const gateA = Promise.withResolvers<number>()
  const gateB = Promise.withResolvers<number>()
  let phase = 1
  const makeRt = () =>
    Runtime.make({
      globals: () => ({
        step: Host.fn(
          async ([which]) => {
            if (phase === 1) {
              if (which === "A") startedA.resolve()
              else startedB.resolve()
              return new Promise(() => {})
            }
            return which === "A" ? await gateA.promise : await gateB.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session()
  await expect(s1.suspend()).rejects.toThrow(Runtime.SuspendError)
  await evalOk(s1, "const base = 10")

  const progA = s1.program('console.log("a1:" + inputs.k); const a = base + (await step("A")); console.log("a2:" + inputs.k); return a', {
    runId: "cell-A",
    bindings: { inputs: { k: "ka" } },
  })
  const progB = s1.program('console.log("b1:" + inputs.k); const b = base + (await step("B")); console.log("b2:" + inputs.k); return b', {
    runId: "cell-B",
    bindings: { inputs: { k: "kb" } },
  })
  const runA = progA.run()
  const runB = progB.run()
  await Promise.all([startedA.promise, startedB.promise])

  const susp = await s1.suspend()
  expect(susp.ok).toBe("suspended")
  expect(await runA).toEqual(susp)
  expect(await runB).toEqual(susp)

  phase = 2
  const rt2 = makeRt()
  const resumed = rt2.experimental.resume(toBytes(susp.state))
  expect(resumed.programs.map((p) => p.runId)).toEqual(["cell-A", "cell-B"])

  // Start cell B before cell A and finish out of order.
  const resBP = resumed.programs[1]!.program.run()
  gateB.resolve(5)
  expect(await resBP).toMatchObject({ ok: true, value: 15, logs: ["b1:kb", "b2:kb"] })

  const resAP = resumed.programs[0]!.program.run()
  gateA.resolve(32)
  expect(await resAP).toMatchObject({ ok: true, value: 42, logs: ["a1:ka", "a2:ka"] })

  expect(await evalOk(resumed.session, "[base, a, b, typeof inputs]")).toEqual([10, 42, 15, "undefined"])
})

test("session snapshot headers list the suspended run ids and every store key they reference", async () => {
  const { store } = makeMemoryStore(0)
  const started = [Promise.withResolvers<void>(), Promise.withResolvers<void>()]
  const runtime = Runtime.make({
    globals: () => ({
      wait: Host.fn(
        ([at]) => {
          started[at as number]!.resolve()
          return new Promise(() => {})
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const a = [1]; const b = [2]; const c = [3]")
  await session.unload(["a"])
  const storeKeys = () => session.bindings().flatMap((binding) => binding.storeKey ?? [])
  expect(session.save().header.session?.storeKeys).toEqual(storeKeys())

  await session.unload(["c"])
  void session.program("await wait(0); a", { runId: "run-A" }).run()
  void session.program("await wait(1); b", { runId: "run-B" }).run()
  await Promise.all(started.map((item) => item.promise))
  const suspended = await session.suspend()
  expect(suspended.state.header.session).toMatchObject({ runIds: ["run-A", "run-B"], storeKeys: storeKeys() })
  expect(storeKeys()).toHaveLength(2)
})

test("psychoscript/effect isolates per-fiber services across concurrent cells and multi-cell resume", async () => {
  const { Context } = await import("effect")
  class Caller extends Context.Service<Caller, string>()("Caller") {}
  const startedA = Promise.withResolvers<void>()
  const startedB = Promise.withResolvers<void>()
  const gateA = Promise.withResolvers<void>()
  const gateB = Promise.withResolvers<void>()
  let phase = 1

  const makeRt = () =>
    EffectRuntime.make({
      globals: () => ({
        whoami: EffectHost.fn(
          ([which]) =>
            Effect.gen(function* () {
              const name = yield* Caller
              yield* Effect.promise(async () => {
                if (phase === 1) {
                  if (which === "A") startedA.resolve()
                  else startedB.resolve()
                  await new Promise(() => {})
                }
                if (which === "A") await gateA.promise
                else await gateB.promise
              })
              return name
            }),
          { type: "async", idempotent: true },
        ),
      }),
    })

  const s1 = makeRt().experimental.session()
  const pA = s1.program('const a = await whoami("A"); return a', { runId: "eff-A" })
  const pB = s1.program('const b = await whoami("B"); return b', { runId: "eff-B" })
  const rA = Effect.runPromise(Effect.provideService(pA.run(), Caller, "fiber-A"))
  const rB = Effect.runPromise(Effect.provideService(pB.run(), Caller, "fiber-B"))
  await Promise.all([startedA.promise, startedB.promise])

  const susp = await Effect.runPromise(s1.suspend())
  expect(susp.ok).toBe("suspended")
  expect(await rA).toEqual(susp)
  expect(await rB).toEqual(susp)

  phase = 2
  const resumed = await Effect.runPromise(makeRt().experimental.resume(toBytes(susp.state)))
  expect(resumed.programs.map((p) => p.runId)).toEqual(["eff-A", "eff-B"])
  const outA = Effect.runPromise(Effect.provideService(resumed.programs[0]!.program.run(), Caller, "resumed-A"))
  const outB = Effect.runPromise(Effect.provideService(resumed.programs[1]!.program.run(), Caller, "resumed-B"))
  gateB.resolve()
  gateA.resolve()
  expect(await outA).toMatchObject({ ok: true, value: "resumed-A" })
  expect(await outB).toMatchObject({ ok: true, value: "resumed-B" })
  expect(await Effect.runPromise(Effect.provideService(resumed.session.eval("[a, b]"), Caller, "check"))).toMatchObject({
    ok: true,
    value: ["resumed-A", "resumed-B"],
  })
})

const gatedRuntime = () => {
  const gates = new Map<string, PromiseWithResolvers<string | void>>()
  const started = new Map<string, PromiseWithResolvers<void>>()
  const get = <T,>(map: Map<string, PromiseWithResolvers<T>>, k: string) => {
    let p = map.get(k)
    if (p === undefined) map.set(k, (p = Promise.withResolvers<T>()))
    return p
  }
  const rt = Runtime.make({
    globals: () => ({
      wait: Host.fn(
        async ([k]: readonly string[]) => {
          get(started, k!).resolve()
          return await get(gates, k!).promise
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  return { rt, wait: (k: string) => get(gates, k), entered: (k: string) => get(started, k).promise }
}

test("concurrent redeclarations allocate fresh cells across await while bare let mutates in place", async () => {
  const { rt, wait, entered } = gatedRuntime()
  const s = rt.experimental.session()
  await evalOk(s, "let shared = 1")

  const c1 = s.eval(`
    const box = "worker-5"; let n = 1; class K { id() { return "k1" } }
    const fromCb = async () => { await wait("c1"); return [box, n, new K().id(), shared] }
    return await fromCb()
  `)
  await entered("c1")
  const c2 = await evalOk(
    s,
    `const box = "worker-12"; let n = 2; class K { id() { return "k2" } }; shared = 9; [box, n, new K().id(), shared]`,
  )
  // Cross-kind const -> var / function also allocates a fresh cell without mutating c1's const box.
  expect(await evalOk(s, `var box = "worker-99"; box`)).toBe("worker-99")
  wait("c1").resolve()

  expect(c2).toEqual(["worker-12", 2, "k2", 9])
  expect(await c1).toMatchObject({ ok: true, value: ["worker-5", 1, "k1", 9] })
  expect(await evalOk(s, `[box, n, new K().id(), shared]`)).toEqual(["worker-99", 2, "k2", 9])
})

test("failed concurrent redeclarations roll back cleanly (orphan, double-reject, and rekind races)", async () => {
  const { rt, wait, entered } = gatedRuntime()
  const s = rt.experimental.session()

  // Orphan race: c1 rejects before init while concurrent c2 succeeds with a fresh cell.
  const c1 = s.eval(`const x = await wait("o1"); return x`)
  await entered("o1")
  const c2 = s.eval(`const x = await wait("o2"); return x`)
  await entered("o2")
  wait("o1").reject(new Error("boom1"))
  expect(await c1).toMatchObject({ ok: false })
  wait("o2").resolve("ok")
  expect(await c2).toMatchObject({ ok: true, value: "ok" })
  expect(await evalOk(s, "x")).toBe("ok")

  // Double-reject chain splicing + in-flight rekind: old const x ("ok") is restored and never mutated.
  const d1 = s.eval(`let x = await wait("d1"); return x`)
  await entered("d1")
  const d2 = s.eval(`let x = await wait("d2"); return x`)
  await entered("d2")
  expect(await s.eval("x = 'bad'")).toMatchObject({ ok: false })
  wait("d1").reject(new Error("fail1"))
  expect(await d1).toMatchObject({ ok: false })
  wait("d2").reject(new Error("fail2"))
  expect(await d2).toMatchObject({ ok: false })
  expect(await evalOk(s, "x")).toBe("ok")
  expect(await s.eval("x = 'nope'")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'x'") },
  })
})

test("save/restore and concurrent suspend/resume keep distinct redeclared const cells", async () => {
  const { rt, entered } = gatedRuntime()
  const s = rt.experimental.session()
  await evalOk(s, `const box = "a"; const readOld = () => box`)
  await evalOk(s, `const box = "b"`)
  const restored = rt.experimental.restore(toBytes(s.save()))
  expect(await evalOk(restored, "[readOld(), box]")).toEqual(["a", "b"])

  const p1 = restored.program(`const box = "w5"; await wait("s1"); return box`, { runId: "r1" }).run()
  await entered("s1")
  const p2 = restored.program(`const box = "w12"; await wait("s2"); return box`, { runId: "r2" }).run()
  await entered("s2")
  const susp = await restored.suspend()
  expect(await p1).toEqual(susp)
  expect(await p2).toEqual(susp)

  const g2 = gatedRuntime()
  const resumed = g2.rt.experimental.resume(toBytes(susp.state))
  const r1 = resumed.programs[0]!.program.run()
  const r2 = resumed.programs[1]!.program.run()
  g2.wait("s1").resolve()
  g2.wait("s2").resolve()
  expect(await r1).toMatchObject({ ok: true, value: "w5" })
  expect(await r2).toMatchObject({ ok: true, value: "w12" })
  expect(await evalOk(resumed.session, "box")).toBe("w12")
})

test("redeclaring an unloaded const faults it in safely for live closures and save/restore", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let gate: PromiseWithResolvers<void> | undefined
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      if (gate !== undefined) await gate.promise
      return blobs.get(key)!
    },
  }
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(s, `const x = { v: 1 }; const getX = () => x.v`)
  await s.unload(["x"])

  // Abort during async pre-fault leaves the existing binding intact.
  gate = Promise.withResolvers<void>()
  const ac = new AbortController()
  const aborted = s.program(`const x = { v: 2 }`).run({ signal: ac.signal }).catch((e) => e)
  ac.abort()
  expect(await aborted).toMatchObject({ name: "AbortError" })
  gate.resolve()
  gate = undefined

  await evalOk(s, `const x = { v: 2 }`)
  expect(await evalOk(s, "[getX(), x.v]")).toEqual([1, 2])
  const restored = rt.experimental.restore(toBytes(s.save()), { store })
  expect(await evalOk(restored, "[getX(), x.v]")).toEqual([1, 2])
})

const withTimeout = async <T>(promise: Promise<T>, label: string, ms = 2000): Promise<T> => {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error(`Timed out after ${ms}ms: ${label}`)), ms)
      }),
    ])
  } finally {
    if (timer !== undefined) clearTimeout(timer)
  }
}

test("same-tick, next-microtask, and post-abort evals after cell completion do not hang on a finished driver", async () => {
  const rt = Runtime.make()
  const s = rt.experimental.session()

  const a = s.eval("1 + 1")
  const b = s.eval("2 + 2")
  expect(await withTimeout(Promise.all([a, b]), "same-tick sync evals")).toMatchObject([
    { ok: true, value: 2 },
    { ok: true, value: 4 },
  ])

  const c = s.eval("10 + 1")
  await Promise.resolve()
  const d = s.eval("20 + 2")
  expect(await withTimeout(Promise.all([c, d]), "next-microtask sync evals")).toMatchObject([
    { ok: true, value: 11 },
    { ok: true, value: 22 },
  ])
  expect(() => s.save()).not.toThrow()

  const gated = gatedRuntime()
  const gs = gated.rt.experimental.session()
  const ac = new AbortController()
  const aborted = gs.eval(`await wait("hang")`, { signal: ac.signal }).catch((e) => e)
  await gated.entered("hang")
  ac.abort()
  const afterAbort = gs.eval("3 + 4")
  const [abortErr, afterRes] = await withTimeout(Promise.all([aborted, afterAbort]), "same-tick eval after abort")
  expect(abortErr).toMatchObject({ name: "AbortError" })
  expect(afterRes).toMatchObject({ ok: true, value: 7 })
  expect(() => gs.save()).not.toThrow()

  const es = EffectRuntime.make().experimental.session()
  const effectResults = await withTimeout(
    Effect.runPromise(Effect.all([es.eval("1 + 1"), es.eval("2 + 2")], { concurrency: "unbounded" })),
    "Effect.all concurrent sync evals",
  )
  expect(effectResults).toMatchObject([
    { ok: true, value: 2 },
    { ok: true, value: 4 },
  ])
})

test("cancelling a cell with an unawaited host call neither leaks nor misattributes the rejection", async () => {
  // Active tag is undefined while sibling waits at await: cancellation rejection must not stay in scheduler.unhandled.
  const g1 = gatedRuntime()
  const s1 = g1.rt.experimental.session()
  const b1 = s1.program(`await wait("b1"); return "b1-ok"`).run()
  await g1.entered("b1")
  const ac1 = new AbortController()
  const a1 = s1.eval(`wait("a1-bg"); await wait("a1-wait")`, { signal: ac1.signal }).catch((e) => e)
  await g1.entered("a1-wait")
  ac1.abort()
  expect(await a1).toMatchObject({ name: "AbortError" })
  const susp1 = await s1.suspend()
  expect(new TextDecoder().decode(toBytes(susp1.state))).not.toContain(
    "Host call was cancelled when the previous cell ended.",
  )
  expect(await b1).toEqual(susp1)

  // Active tag belongs to sibling B (paused on an unloaded-binding fault) or to A itself (fault rejection with
  // clearFrameNow): A's cancelled host call must not leak into unhandled or show up in B's warnings.
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let getGate: PromiseWithResolvers<void> | undefined
  let getEntered: PromiseWithResolvers<void> | undefined
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      getEntered?.resolve()
      if (getGate !== undefined) await getGate.promise
      return blobs.get(key)!
    },
  }
  const g2 = gatedRuntime()
  const s2 = g2.rt.experimental.session({ store })
  await evalOk(s2, "const cold = 42")
  await s2.unload(["cold"])

  const ac2 = new AbortController()
  const a2 = s2.eval(`wait("a2-bg"); await wait("a2-wait")`, { signal: ac2.signal }).catch((e) => e)
  await g2.entered("a2-wait")
  getGate = Promise.withResolvers<void>()
  getEntered = Promise.withResolvers<void>()
  const b2 = s2.eval("return cold + 1")
  await getEntered.promise
  ac2.abort()
  expect(await a2).toMatchObject({ name: "AbortError" })
  getGate.resolve()
  getGate = undefined
  getEntered = undefined
  const b2Res = await b2
  expect(b2Res).toMatchObject({ ok: true, value: 43 })
  expect(b2Res.ok && b2Res.warnings).toBeUndefined()

  // Active tag is A itself when cancelCell clears A's faulting frame while sibling B stays alive.
  await s2.unload(["cold"])
  const b3 = s2.program(`await wait("b3"); return "b3-ok"`).run()
  await g2.entered("b3")
  getGate = Promise.withResolvers<void>()
  getEntered = Promise.withResolvers<void>()
  const a3 = s2.eval(`wait("a3-bg"); return cold`).catch((e) => e)
  await getEntered.promise
  getGate.reject(new SnapshotError("store failed"))
  getGate = undefined
  getEntered = undefined
  expect(await a3).toBeInstanceOf(SnapshotError)
  const susp2 = await s2.suspend()
  expect(new TextDecoder().decode(toBytes(susp2.state))).not.toContain(
    "Host call was cancelled when the previous cell ended.",
  )
  expect(await b3).toEqual(susp2)
})

test("session snapshots prune source.outer to referenced bindings and scale linearly across closures", async () => {
  const rt = Runtime.make()
  const measure = async (count: number) => {
    const s = rt.experimental.session()
    for (let i = 0; i < count; i++) {
      const prev = i > 0 ? `v${i - 1}` : "0"
      await evalOk(s, `const v${i} = ${i}; const f${i} = () => v${i} + ${prev}`)
    }
    const snap = s.save()
    return { snap, bytes: toBytes(snap) }
  }
  const small = await measure(100)
  const large = await measure(220)
  for (const source of large.snap.header.sources) {
    expect(source.outer!.length).toBeLessThanOrEqual(1)
  }
  expect(large.bytes.byteLength / small.bytes.byteLength).toBeLessThan(2.5)

  const restored = rt.experimental.restore(large.bytes)
  const checks = await evalOk(
    restored,
    `[${Array.from({ length: 220 }, (_, i) => `f${i}() === ${i + (i > 0 ? i - 1 : 0)}`).join(",")}]`,
  )
  expect((checks as Array<boolean>).every(Boolean)).toBe(true)
})

test("pruned source.outer preserves typeof, const errors, shadowing, destructuring, for..of, and classes", async () => {
  const rt = Runtime.make()
  const s = rt.experimental.session()
  await evalOk(s, "const locked = 10; let counter = 1; var shared = 2; const unusedA = 1; const unusedB = 2")
  await evalOk(s, "class Base { base() { return locked } }")
  await evalOk(s, "const keySym = 'computed_key_value'; const initVal = 7")
  await evalOk(
    s,
    `
    const unusedShadow = 99
    function readTypeof() { return [typeof locked, typeof missingGlobal] }
    function mutateConst() { try { locked = 20; return 'ok' } catch (e) { return e.name } }
    function updateAll(arr) {
      let unusedA = 500
      for (counter of arr) {}
      ;({ shared } = { shared: shared + 5 })
      return [unusedA, counter, shared]
    }
    const nested = () => () => locked + counter
    class Sub extends Base {
      field = initVal;
      [keySym]() { return this.base() + this.field }
    }
    const inst = new Sub()
  `,
  )
  const snap = s.save()
  const last = snap.header.sources[snap.header.sources.length - 1]!
  const names = new Set(last.outer!.map(([name]) => name))
  expect(names.has("unusedA")).toBe(false)
  expect(names.has("unusedB")).toBe(false)
  expect(names.has("locked")).toBe(true)
  expect(names.has("counter")).toBe(true)
  expect(names.has("shared")).toBe(true)
  expect(names.has("Base")).toBe(true)
  expect(names.has("keySym")).toBe(true)
  expect(names.has("initVal")).toBe(true)

  const restored = rt.experimental.restore(toBytes(snap))
  expect(await evalOk(restored, "readTypeof()")).toEqual(["number", "undefined"])
  expect(await evalOk(restored, "mutateConst()")).toBe("TypeError")
  expect(await evalOk(restored, "updateAll([3, 4])")).toEqual([500, 4, 7])
  expect(await evalOk(restored, "nested()()")).toBe(14)
  expect(await evalOk(restored, "inst[keySym]()")).toBe(17)
})

test("unloaded islands intern repeated strings and prune outer bindings across fault-in", async () => {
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
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(s, "const unrelated1 = 1; const unrelated2 = 2; const factor = 3")
  await evalOk(
    s,
    `
    const longVal = "repeated_island_payload_segment_0123456789"
    const payload = {
      items: Array.from({ length: 20 }, (_, i) => ({ status_label: longVal, row_index: i })),
      fn: (x) => x * factor,
    }
  `,
  )
  const { keys } = await s.unload(["payload"])
  const blob = JSON.parse(new TextDecoder().decode(blobs.get(keys[0]!)!)) as {
    strings?: Array<string>
    sources: Array<{ outer: Array<[string, string]> }>
  }
  expect(blob.strings).toContain("status_label")
  expect(blob.strings).toContain("repeated_island_payload_segment_0123456789")
  expect(blob.sources.flatMap((src) => src.outer.map(([n]) => n))).not.toContain("unrelated1")

  const restored = rt.experimental.restore(toBytes(s.save()), { store })
  expect(await evalOk(restored, "[payload.items[0].status_label, payload.items[19].row_index, payload.fn(5)]")).toEqual([
    "repeated_island_payload_segment_0123456789",
    19,
    15,
  ])
})