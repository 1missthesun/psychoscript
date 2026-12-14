import { describe, expect, test } from "bun:test"
import { Effect, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/effect/index.js"
import { Host as PromiseHost, type Json, Runtime as PromiseRuntime } from "../src/index.js"

// `limits.maxValueDepth`: how deep a value may nest where it crosses to or from the host, and in `JSON.stringify`.

// A view of `n` nested nodes, as program code, `v`: the innermost node's `children` is `n * 2 - 1` deep.
const view = (n: number) =>
  `let v = { id: 0, children: [] }; for (let i = 1; i < ${n}; i++) v = { id: i, children: [v] };`
const hostView = (n: number) => {
  let v: unknown = { id: 0, children: [] }
  for (let i = 1; i < n; i++) v = { id: i, children: [v] }
  return v
}

const runtime = (limits?: Runtime.Limits) => {
  const taken: Array<unknown> = []
  const made = Runtime.make({
    limits,
    globals: () => ({
      take: Host.fn(([value]) => void taken.push(value)),
      give: Host.fn(([n]) => hostView(n as number)),
    }),
  })
  return { taken, run: (code: string) => Effect.runPromise(made.execute(code)) }
}

const message = (result: Runtime.Result | Runtime.Outcome) => (result.ok === false ? result.error.message : undefined)

describe("limits.maxValueDepth", () => {
  test("the default is 256", async () => {
    for (const limits of [undefined, {}]) {
      const { run, taken } = runtime(limits)
      // 128 nodes: 255 deep; 129 nodes: 257.
      expect(await run(`${view(128)} take(v); give(128); JSON.stringify(v); return [Promise.resolve(v)]`)).toMatchObject({
        ok: true,
      })
      expect(taken).toEqual([hostView(128)])
      expect(message(await run(`${view(129)} take(v)`))).toStartWith(
        "TypeError: Argument 1 to take exceeds the maximum value depth of 256.",
      )
      expect(message(await run(`give(129)`))).toContain("exceeds the maximum value depth of 256.")
      expect(message(await run(`${view(129)} return v`))).toStartWith("RangeError: Value exceeds the maximum depth of 256.")
      expect(message(await run(`${view(129)} JSON.stringify(v)`))).toStartWith(
        "RangeError: Value exceeds the maximum depth of 256.",
      )
    }
  })

  test("32 gives the errors a shallow limit gives", async () => {
    for (const limits of [{ maxValueDepth: 32 }]) {
      const { run, taken } = runtime(limits)
      // 16 nodes: 31 deep; 17 nodes: 33.
      expect(await run(`${view(16)} take(v); give(16); JSON.stringify(v); return v`)).toMatchObject({ ok: true })
      expect(taken).toEqual([hostView(16)])
      expect(message(await run(`${view(17)} take(v)`))).toStartWith(
        "TypeError: Argument 1 to take exceeds the maximum value depth of 32.",
      )
      expect(message(await run(`give(17)`))).toContain("exceeds the maximum value depth of 32.")
      expect(message(await run(`${view(17)} return v`))).toStartWith("RangeError: Value exceeds the maximum depth of 32.")
      expect(message(await run(`${view(17)} JSON.stringify(v)`))).toStartWith(
        "RangeError: Value exceeds the maximum depth of 32.",
      )
      // The walk a result holding a promise takes allows 100, as before.
      expect(message(await run(`${view(51)} return [Promise.resolve(v)]`))).toStartWith(
        "RangeError: Value exceeds the maximum depth of 100.",
      )
    }
  })

  test("202 lets a 100-node view cross both ways and through JSON.stringify", async () => {
    const { run, taken } = runtime({ maxValueDepth: 202 })
    const expected = hostView(100)
    expect(await run(`${view(100)} take(v); return v`)).toMatchObject({ ok: true, value: expected })
    expect(taken).toEqual([expected])
    expect(await run(`const g = give(100); return g`)).toMatchObject({ ok: true, value: expected })
    expect(await run(`${view(100)} return JSON.parse(JSON.stringify(v))`)).toMatchObject({ ok: true, value: expected })
    // The prelude walk: a result holding a promise, and JSON.stringify with a replacer.
    expect(await run(`${view(100)} return [Promise.resolve(v)]`)).toMatchObject({ ok: true, value: [expected] })
    expect(await run(`${view(100)} return JSON.parse(JSON.stringify(v, (k, x) => x))`)).toMatchObject({
      ok: true,
      value: expected,
    })
  })

  test("past the limit, the same errors name it", async () => {
    const { run } = runtime({ maxValueDepth: 202 })
    // 102 nodes: 203 deep.
    expect(message(await run(`${view(102)} take(v)`))).toStartWith(
      "TypeError: Argument 1 to take exceeds the maximum value depth of 202.",
    )
    expect(message(await run(`give(102)`))).toContain("exceeds the maximum value depth of 202.")
    for (const code of ["return v", "JSON.stringify(v)", "JSON.stringify(v, (k, x) => x)", "return [Promise.resolve(v)]"]) {
      expect(message(await run(`${view(102)} ${code}`))).toStartWith(
        "RangeError: Value exceeds the maximum depth of 202.",
      )
    }
  })

  test("is an integer from 1 to 256", () => {
    for (const maxValueDepth of [1, 256]) expect(() => Runtime.make({ limits: { maxValueDepth } })).not.toThrow()
    for (const maxValueDepth of [0, 257, 1.5, Number.NaN]) {
      expect(() => Runtime.make({ limits: { maxValueDepth } })).toThrow(
        new RangeError("maxValueDepth must be an integer from 1 to 256."),
      )
    }
  })

  test("a saved run records its depth only when set, and keeps it", async () => {
    const suspended = async (limits?: Runtime.Limits) => {
      let waiting!: () => void
      const started = new Promise<void>((resolve) => (waiting = resolve))
      const made = Runtime.make({
        limits,
        globals: () => ({
          wait: Host.fn(() => Effect.andThen(Effect.sync(waiting), Effect.never), { type: "async", idempotent: true }),
        }),
      })
      const program = made.program(`await wait(); ${view(100)} return v`)
      const fiber = Effect.runFork(program.run())
      await started
      const saved = await Effect.runPromise(program.suspend())
      await Effect.runPromise(Fiber.join(fiber))
      if (saved.ok !== "suspended") throw new Error("expected a suspended run")
      // Resumed in a runtime with the default depth: the saved one applies.
      const resumer = Runtime.make({ globals: () => ({ wait: Host.fn(() => 1, { type: "async", idempotent: true }) }) })
      const again = await Effect.runPromise(resumer.resume(toBytes(saved.state)).run())
      return { header: saved.state.header, again }
    }
    const plain = await suspended()
    expect(plain.header.limits).toEqual({ timeoutMs: null, maxOutputBytes: null })
    expect(plain.again).toMatchObject({ ok: true, value: hostView(100) })
    const shallow = await suspended({ maxValueDepth: 32 })
    expect(shallow.header.limits).toEqual({ timeoutMs: null, maxOutputBytes: null, maxValueDepth: 32 })
    expect(message(shallow.again)).toStartWith("RangeError: Value exceeds the maximum depth of 32.")
  })
})

// Data `n` arrays deep around 0, and how deep such data is; neither recurses.
const nested = (n: number) => {
  let v: unknown = 0
  for (let i = 0; i < n; i++) v = [v]
  return v
}
const depthOf = (v: unknown) => {
  let n = 0
  for (; Array.isArray(v); n++) v = v[0]
  return v === 0 ? n : undefined
}

// Suspends `program` once `ready` opens, trying again while a call it waits on is still running.
const suspendWhen = async (program: PromiseRuntime.Program, ready: Promise<void>) => {
  const ran = program.run()
  await ready
  for (let tries = 0; ; tries++) {
    const saved = await program.suspend().catch((error: unknown) => {
      if (tries < 1000) return undefined
      throw error
    })
    if (saved !== undefined) {
      expect(await ran).toBe(saved)
      if (saved.ok !== "suspended") throw new Error("expected a suspended run")
      return saved.state
    }
    await new Promise((resolve) => setTimeout(resolve, 1))
  }
}

describe("host data past the bound", () => {
  // `mark()` sets the run's metadata `metadata` deep; `job()` is a durable call holding data `data` deep, whose wait
  // reports how deep the data it got is, then holds or returns 1.
  const holding = (metadata: number, data: number, hold: boolean, waited: (depth: number | undefined) => void) =>
    PromiseRuntime.make({
      globals: (run) => ({
        mark: PromiseHost.fn(() => {
          run.metadata = nested(metadata) as Json
        }),
        job: PromiseHost.durableFn({
          start: () => nested(data) as Json,
          wait: (d) => {
            waited(depthOf(d))
            return hold ? new Promise(() => {}) : 1
          },
          cancel: () => {},
        }),
      }),
    })

  // A durable call's data and the run's metadata are the host's, never values that cross into the program, so they
  // may nest past `maxValueDepth`: a suspended run moves them through bytes at any depth.
  test("metadata and a durable call's data move through bytes", async () => {
    for (const n of [257, 2_000, 100_000, 1_000_000]) {
      for (const [metadata, data] of [
        [n, 0],
        [0, n],
      ] as const) {
        let started!: () => void
        const ready = new Promise<void>((resolve) => (started = resolve))
        const program = holding(metadata, data, true, () => started()).program("mark(); return await job()")
        const bytes = toBytes(await suspendWhen(program, ready))
        const seen: Array<number | undefined> = []
        const again = await holding(0, 0, false, (depth) => seen.push(depth))
          .resume(bytes)
          .run()
        if (again.ok !== true) throw new Error("expected the run to end")
        expect([again.value, seen, depthOf(again.metadata)]).toEqual([1, [data], metadata])
      }
    }
  })

  test("deep metadata is written as JSON.stringify writes it", async () => {
    // Each level is an object with a key to escape, a member left out, and an array with a hole and text to escape.
    const level = (inner: unknown) => ({ 'k"': [inner, undefined, "é\n", , null], gone: undefined, n: -0 })
    const [before, after] = JSON.stringify(level("@")).split('"@"') as [string, string]
    let metadata: unknown = 0
    for (let i = 0; i < 100_000; i++) metadata = level(metadata)
    let started!: () => void
    const ready = new Promise<void>((resolve) => (started = resolve))
    const runtime = PromiseRuntime.make({
      globals: (run) => ({
        job: PromiseHost.durableFn({
          start: () => {
            run.metadata = metadata as Json
            return null
          },
          wait: () => {
            started()
            return new Promise(() => {})
          },
          cancel: () => {},
        }),
      }),
    })
    const text = new TextDecoder().decode(toBytes(await suspendWhen(runtime.program("await job()"), ready)))
    expect(text.includes(`"metadata":${before.repeat(100_000)}0${after.repeat(100_000)}},"roots":`)).toBe(true)
  })

  // `give()` returns data `n` deep, which the run holds until the program takes it: a suspend before that saves it,
  // and the program meets the depth bound when it takes it, as it does without a suspend.
  test("a host call's result saved before the program takes it", async () => {
    const code = `const p = give(); while (held()) {} try { await p; return "taken" } catch (e) { return String(e) }`
    const giving = (n: number, hold: boolean, given?: () => void) => {
      let holding = hold
      return {
        release: () => (holding = false),
        runtime: PromiseRuntime.make({
          limits: { maxValueDepth: 256 },
          globals: () => ({
            give: PromiseHost.fn(
              () => {
                if (given === undefined) throw new Error("called again")
                given()
                return nested(n)
              },
              { type: "async" },
            ),
            held: PromiseHost.fn(() => holding),
          }),
        }),
      }
    }
    for (const n of [256, 257, 2_000, 100_000, 1_000_000]) {
      const expected = await giving(n, false, () => {}).runtime.execute(code)
      expect(expected.ok).toBe(true)
      if (n === 256) expect(expected).toMatchObject({ value: "taken" })
      else expect(expected).toMatchObject({ value: expect.stringContaining("exceeds the maximum value depth of 256.") })
      let given!: () => void
      const ready = new Promise<void>((resolve) => (given = resolve))
      const first = giving(n, true, given)
      const state = await suspendWhen(first.runtime.program(code), ready)
      first.release()
      const again = await giving(n, false).runtime.resume(toBytes(state)).run()
      expect(again).toEqual(expected)
    }
  })
})
