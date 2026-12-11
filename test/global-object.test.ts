import { describe, expect, test } from "bun:test"
import { Host, Runtime, SnapshotError, toBytes } from "../src/index.js"

// `globalObject`: an ordinary object bound to a name, whose own data properties names nothing declares fall back to.

const globalObject = { name: "globalThis" } as const

const ok = async (result: Promise<Runtime.Result>) => {
  const settled = await result
  if (!settled.ok) throw new Error(settled.error.message)
  return settled.value
}

const failure = async (result: Promise<Runtime.Result>) => {
  const settled = await result
  if (settled.ok) throw new Error(`expected a failure, got ${JSON.stringify(settled.value)}`)
  return settled.error.message
}

const memoryStore = (): Runtime.SessionStore => {
  const blobs = new Map<string, Uint8Array>()
  return {
    put: (bytes) => {
      const key = `blob_${blobs.size + 1}`
      blobs.set(key, new Uint8Array(bytes))
      return key
    },
    get: (key) => blobs.get(key)!,
  }
}

// A runtime whose idempotent `wait` never settles, so a run can be suspended while it waits, or settles at once.
const waiting = (settles = false) => {
  const started = Promise.withResolvers<void>()
  const runtime = Runtime.make({
    globalObject,
    globals: () => ({
      wait: Host.fn(
        () => {
          started.resolve()
          return settles ? Promise.resolve(null) : new Promise(() => {})
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  return { runtime, started: started.promise }
}

describe("off by default", () => {
  test("no global object and no fallback for bare names", async () => {
    const runtime = Runtime.make()
    expect(await failure(runtime.execute("globalThis.x = 1"))).toContain("Unknown identifier 'globalThis'.")
    expect(await ok(runtime.execute("typeof globalThis"))).toBe("undefined")
    const session = runtime.experimental.session()
    await ok(session.eval("const globalThis = {}; globalThis.x = 1"))
    expect(await failure(session.eval("x"))).toContain("Unknown identifier 'x'.")
    expect(await ok(session.eval("const globalThis = 2; globalThis"))).toBe(2)
  })
})

describe("in a run", () => {
  const runtime = Runtime.make({
    globalObject: { ...globalObject, properties: { seed: { n: 1 } } },
    globals: () => ({ path: Host.fn(() => "host") }),
  })

  test("reads and typeof see its own data properties", async () => {
    expect(await ok(runtime.execute("globalThis.x = 1; [x, seed.n, typeof x, typeof nope, typeof globalThis]"))).toEqual([
      1,
      1,
      "number",
      "undefined",
      "object",
    ])
    expect(await failure(runtime.execute("nope"))).toContain("Unknown identifier 'nope'.")
    // Only own properties: inherited ones aren't globals.
    expect(await failure(runtime.execute("hasOwnProperty"))).toContain("Unknown identifier 'hasOwnProperty'.")
  })

  test("assigning sets a property it has and refuses a new one", async () => {
    expect(await ok(runtime.execute("globalThis.x = 1; x = 2; x += 1; [x, globalThis.x]"))).toEqual([3, 3])
    expect(await failure(runtime.execute("y = 1"))).toContain("Unknown identifier 'y'.")
    expect(await failure(runtime.execute("Object.freeze(globalThis); seed = 2"))).toContain("read only")
  })

  test('undeclaredAssignment: "create" adds the property', async () => {
    const creating = Runtime.make({ globalObject: { ...globalObject, undeclaredAssignment: "create" } })
    expect(await ok(creating.execute("y = 3; const read = () => y; [y, globalThis.y, read()]"))).toEqual([3, 3, 3])
    expect(await failure(creating.execute("Object.preventExtensions(globalThis); z = 1"))).toContain("z")
  })

  test("it is an ordinary object: delete, Object.keys and spread", async () => {
    expect(
      await ok(runtime.execute("globalThis.x = 1; const keys = Object.keys(globalThis); delete globalThis.x; [keys, typeof x, { ...globalThis }]")),
    ).toEqual([["seed", "x"], "undefined", { seed: { n: 1 } }])
  })

  test("host globals and declarations come first", async () => {
    expect(await ok(runtime.execute("globalThis.path = 1; [typeof path, path()]"))).toEqual(["function", "host"])
    expect(await ok(runtime.execute("globalThis.x = 1; const f = () => x; let x = 2; f()"))).toBe(2)
    expect(await failure(runtime.execute("globalThis.path = 1; path = 2"))).toContain("Cannot assign to constant 'path'.")
    expect(await failure(runtime.execute("globalThis = {}"))).toContain("Cannot assign to constant 'globalThis'.")
  })

  test("bare names don't reach accessors", async () => {
    const message = await failure(runtime.execute("Object.defineProperty(globalThis, 'g', { get: () => 1 }); g"))
    expect(message).toContain("'g' is an accessor property of globalThis; use globalThis.g to reach it.")
    expect(await failure(runtime.execute("Object.defineProperty(globalThis, 'g', { set: (v) => {} }); g = 1"))).toContain(
      "accessor property",
    )
  })

  test("each run gets its own", async () => {
    await ok(runtime.execute("globalThis.x = 1"))
    expect(await ok(runtime.execute("typeof x"))).toBe("undefined")
  })

  test("a suspended run keeps it", async () => {
    const parked = waiting()
    const program = parked.runtime.program("globalThis.x = 1; globalThis.o = { n: 2 }; await wait(); x + o.n")
    void program.run()
    await parked.started
    const suspended = await program.suspend()
    if (suspended.ok !== "suspended") throw new Error("expected a suspended run")
    expect(await waiting(true).runtime.resume(toBytes(suspended.state)).run()).toMatchObject({ ok: true, value: 3 })
  })

  test("invalid options are refused", () => {
    expect(() => Runtime.make({ globalObject: { name: "not a name" } })).toThrow("globalObject.name must be an identifier.")
    expect(() => Runtime.make({ globalObject: { name: "Math" } })).toThrow("globalObject.name 'Math' is a built-in global.")
    expect(() =>
      Runtime.make({ globalObject: { name: "g", undeclaredAssignment: "ignore" as "throw" } }),
    ).toThrow('globalObject.undeclaredAssignment must be "throw" or "create".')
  })

  test("a host global or binding of its name is refused", async () => {
    const clashing = Runtime.make({ globalObject, globals: () => ({ globalThis: 1 }) })
    await expect(clashing.execute("1")).rejects.toThrow("globalObject.name 'globalThis' is already a global")
    expect(() => clashing.experimental.session()).toThrow("globalObject.name 'globalThis' is already a global")
    await expect(Runtime.make({ globalObject }).execute("1", { bindings: { globalThis: 1 } })).rejects.toThrow(
      "is already a global",
    )
  })
})

describe("in a session", () => {
  const runtime = Runtime.make({ globalObject: { ...globalObject, properties: { seed: 1 } } })

  test("one global object for every cell, as a const binding no cell may declare", async () => {
    const session = runtime.experimental.session()
    const early = "const later = () => [typeof x, typeof x === 'number' ? x : null]"
    await ok(session.eval(early))
    expect(await ok(session.eval("later()"))).toEqual(["undefined", null])
    await ok(session.eval("globalThis.x = 1"))
    expect(await ok(session.eval("x = x + seed; [x, later()]"))).toEqual([2, ["number", 2]])
    expect(await failure(session.eval("const globalThis = {}"))).toContain(
      "Cannot declare top-level 'globalThis' because it is the global object.",
    )
    expect(await failure(session.eval("globalThis = {}"))).toContain("Cannot assign to constant 'globalThis'.")
    expect(session.bindings().find((binding) => binding.name === "globalThis")).toMatchObject({
      kind: "const",
      cellId: "cell-0",
      type: "object",
    })
  })

  test("save and restore keep it", async () => {
    const session = runtime.experimental.session()
    await ok(session.eval("globalThis.x = 1; const read = () => [x, seed]"))
    const restored = runtime.experimental.restore(toBytes(session.save()))
    expect(await ok(restored.eval("x = 5; read()"))).toEqual([5, 1])
    const again = runtime.experimental.restore(restored.save())
    expect(await ok(again.eval("[x, globalThis.x, read()]"))).toEqual([5, 5, [5, 1]])
  })

  test("a cell suspended mid-run keeps it", async () => {
    const parked = waiting()
    const session = parked.runtime.experimental.session()
    await ok(session.eval("globalThis.x = 1"))
    void session.program("globalThis.y = 2; await wait(); x + y").run()
    await parked.started
    const suspended = await session.suspend()
    const resumed = waiting(true).runtime.experimental.resume(toBytes(suspended.state))
    expect(await resumed.program.run()).toMatchObject({ ok: true, value: 3 })
    expect(await ok(resumed.session.eval("[x, y]"))).toEqual([1, 2])
  })

  test("an unloaded global object is loaded back for a bare name", async () => {
    const store = memoryStore()
    const session = runtime.experimental.session({ store })
    await ok(session.eval("globalThis.x = 1"))
    expect((await session.unload(["globalThis"])).unloaded).toEqual(["globalThis"])
    expect(await ok(session.eval("x = x + 1; x"))).toBe(2)
    await session.unload(["globalThis"])
    const restored = runtime.experimental.restore(session.save(), { store })
    expect(await ok(restored.eval("[typeof x, x]"))).toEqual(["number", 2])
  })

  test("a restored session takes its plain-object binding of that name as the global object", async () => {
    const plain = Runtime.make().experimental.session()
    await ok(plain.eval("const globalThis = {}"))
    await ok(plain.eval("globalThis.kept = 9"))
    const adopted = runtime.experimental.restore(toBytes(plain.save()))
    expect(await ok(adopted.eval("[kept, typeof seed]"))).toEqual([9, "undefined"])
    expect(adopted.bindings().find((binding) => binding.name === "globalThis")).toMatchObject({ kind: "const", cellId: "cell-1" })
    // A session that has no binding of that name gets a new global object.
    const fresh = runtime.experimental.restore(Runtime.make().experimental.session().save())
    expect(await ok(fresh.eval("seed"))).toBe(1)
  })

  test("a restored session whose binding of that name isn't a plain object is refused", async () => {
    const plain = Runtime.make().experimental.session()
    await ok(plain.eval("let globalThis = []"))
    expect(() => runtime.experimental.restore(plain.save())).toThrow(SnapshotError)
    expect(() => runtime.experimental.restore(plain.save())).toThrow(
      "The session's 'globalThis' binding can't be the global object: it isn't a plain object.",
    )
  })

  test("faulting an unloaded global object preserves live stack operands on read, typeof, and write", async () => {
    const store = memoryStore()
    const session = runtime.experimental.session({ store })
    await ok(session.eval("globalThis.x = 7"))
    expect((await session.unload(["globalThis"])).unloaded).toEqual(["globalThis"])
    expect(await ok(session.eval("10 + (20 + x)"))).toBe(37)
    expect((await session.unload(["globalThis"])).unloaded).toEqual(["globalThis"])
    expect(await ok(session.eval("const pair = (a, b) => [a, b]; pair(1, typeof x)"))).toEqual([1, "number"])
    expect((await session.unload(["globalThis"])).unloaded).toEqual(["globalThis"])
    expect(await ok(session.eval("10 + (x = 9)"))).toBe(19)
    expect(await ok(session.eval("x"))).toBe(9)
  })

  test("an unloaded non-plain legacy global binding is refused when faulted in directly", async () => {
    const store = memoryStore()
    const plain = Runtime.make().experimental.session({ store })
    await ok(plain.eval("let globalThis = [1, 2]"))
    expect((await plain.unload(["globalThis"])).unloaded).toEqual(["globalThis"])
    const adopted = runtime.experimental.restore(toBytes(plain.save()), { store })
    expect(adopted.bindings().find((b) => b.name === "globalThis")?.loaded).toBe(false)
    await expect(adopted.eval("globalThis.length")).rejects.toThrow(SnapshotError)
    await expect(adopted.eval("globalThis.length")).rejects.toThrow(
      "The session's 'globalThis' binding can't be the global object: it isn't a plain object.",
    )
    expect(adopted.bindings().find((b) => b.name === "globalThis")?.loaded).toBe(false)
  })

  test("a legacy closure or queued redeclaration cannot overwrite an adopted const global object binding", async () => {
    const plain = Runtime.make().experimental.session()
    await ok(plain.eval("let globalThis = { kept: 1 }; const replace = (v) => { globalThis = v }"))
    const adopted = runtime.experimental.restore(toBytes(plain.save()))
    expect(await failure(adopted.eval("replace([])"))).toContain("Cannot assign to constant 'globalThis'.")
    expect(await ok(adopted.eval("kept"))).toBe(1)

    // Queued var/function redeclaration in a suspended legacy cell emits PUT_UPVAL INIT.
    const started = Promise.withResolvers<void>()
    const legacy = Runtime.make({
      globals: () => ({
        wait: Host.fn(
          () => {
            started.resolve()
            return new Promise(() => {})
          },
          { type: "async", idempotent: true },
        ),
      }),
    }).experimental.session()
    await ok(legacy.eval("var globalThis = { kept: 7 }"))
    void legacy.program("await wait(); var globalThis = []").run()
    await started.promise
    const suspended = await legacy.suspend()
    const resumed = waiting(true).runtime.experimental.resume(toBytes(suspended.state))
    const outcome = await resumed.program.run()
    expect(outcome.ok).toBe(false)
    if (outcome.ok !== false) throw new Error("expected failure")
    expect(outcome.error.message).toContain("Cannot assign to constant 'globalThis'.")
    expect(await ok(resumed.session.eval("kept"))).toBe(7)
    expect(resumed.session.bindings().find((b) => b.name === "globalThis")?.kind).toBe("const")
  })

  test(
    "cold VM warmup runs isolated from unloaded globalThis, caller globals, tagged templates, and pending promises",
    async () => {
      const blobs: Record<string, string> = {}
      let next = 0
      const store: Runtime.SessionStore = {
        put: (bytes) => {
          const key = `blob_${++next}`
          blobs[key] = Buffer.from(bytes).toString("base64")
          return key
        },
        get: (key) => new Uint8Array(Buffer.from(blobs[key]!, "base64")),
      }
      const plain = Runtime.make().experimental.session({ store })
      await ok(
        plain.eval(
          "const globalThis = {}; globalThis.kept = 42; const tag = (s) => s; const getTpl = () => tag`hello`; const firstTpl = getTpl(); let resolvePending; const pending = new Promise((r) => { resolvePending = r })",
        ),
      )
      await ok(plain.eval("const other = 1"))
      await plain.trim({ all: true })
      expect(plain.bindings().find((b) => b.name === "globalThis")?.loaded).toBe(false)
      const saved = Buffer.from(toBytes(plain.save())).toString("base64")

      // Run (1) and (2) in separate cold Bun processes so each exercises cold warmup (warmed === false).
      const runChild = async (code: string) => {
        const child = Bun.spawn(["bun", "-e", code], {
          env: { ...process.env, SNAP: JSON.stringify({ saved, blobs }) },
          stdout: "pipe",
          stderr: "pipe",
        })
        const timer = setTimeout(() => child.kill(), 5000)
        const [stdout, stderr, codeExit] = await Promise.all([
          new Response(child.stdout).text(),
          new Response(child.stderr).text(),
          child.exited,
        ])
        clearTimeout(timer)
        expect({ code: codeExit, stderr }).toMatchObject({ code: 0 })
        return JSON.parse(stdout)
      }

      const hostCheck = await runChild(`
        import { Host, Runtime } from "${new URL("../src/index.ts", import.meta.url).href}"
        let hostCalls = 0
        const rt = Runtime.make({
          globals: () => ({
            String: { fromCharCode: Host.fn(() => { hostCalls++; return "x" }) },
          }),
        })
        const res = await rt.execute("21")
        console.log(JSON.stringify({ hostCalls, res }))
      `)
      expect(hostCheck).toMatchObject({ hostCalls: 0, res: { ok: true, value: 21 } })

      const restoreCheck = await runChild(`
        import { Runtime } from "${new URL("../src/index.ts", import.meta.url).href}"
        const payload = JSON.parse(process.env.SNAP!)
        let storeGets = 0
        const store = {
          get: (k) => { storeGets++; return new Uint8Array(Buffer.from(payload.blobs[k], "base64")) },
          put: () => "unused",
        }
        const rt = Runtime.make({ globalObject: { name: "globalThis" } })
        const session = rt.experimental.restore(new Uint8Array(Buffer.from(payload.saved, "base64")), { store })
        const beforeLoaded = session.bindings().find((b) => b.name === "globalThis")?.loaded
        const a = await session.eval("1 + 1")
        const afterArithLoaded = session.bindings().find((b) => b.name === "globalThis")?.loaded
        const getsAfterArith = storeGets
        const tplSame = await session.eval("getTpl() === firstTpl")
        const pendingSettled = await session.eval("resolvePending(99); await pending")
        const snapAfter = session.save() as unknown as { records: Array<{ t?: string; f?: Array<unknown> }> }
        const schedRec = snapAfter.records.find((r) => r.t === "VmScheduler")
        const b = await session.eval("10 + kept")
        console.log(JSON.stringify({
          beforeLoaded,
          a,
          afterArithLoaded,
          getsAfterArith,
          tplSame,
          pendingSettled,
          schedFields: schedRec?.f,
          b,
          getsAtEnd: storeGets,
        }))
      `)
      expect(restoreCheck).toMatchObject({
        beforeLoaded: false,
        a: { ok: true, value: 2 },
        afterArithLoaded: false,
        getsAfterArith: 0,
        tplSame: { ok: true, value: true },
        pendingSettled: { ok: true, value: 99 },
        b: { ok: true, value: 52 },
      })
      // VmScheduler fields: [intrinsicThen, queue, parked, head, pending, nextID, ...]
      expect(restoreCheck.schedFields[4]).toBe(0)
      expect(restoreCheck.schedFields[5]).toBeGreaterThanOrEqual(1)
      expect(restoreCheck.getsAtEnd).toBeGreaterThanOrEqual(1)
    },
    15_000,
  )
})
