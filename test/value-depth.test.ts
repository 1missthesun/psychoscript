import { describe, expect, test } from "bun:test"
import { Effect, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/effect/index.js"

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
  test("the default is 32, with the same errors as before", async () => {
    for (const limits of [undefined, {}]) {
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
    expect(message(plain.again)).toStartWith("RangeError: Value exceeds the maximum depth of 32.")
    const deep = await suspended({ maxValueDepth: 202 })
    expect(deep.header.limits).toEqual({ timeoutMs: null, maxOutputBytes: null, maxValueDepth: 202 })
    expect(deep.again).toMatchObject({ ok: true, value: hostView(100) })
  })
})
