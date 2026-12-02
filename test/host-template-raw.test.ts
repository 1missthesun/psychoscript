import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import { Host, Runtime } from "../src/effect/index.js"
import * as Promised from "../src/index.js"

const value = async (runtime: Runtime.Runtime, code: string) => {
  const result = await Effect.runPromise(runtime.execute(code) as Effect.Effect<Runtime.Result>)
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return result.value
}

describe("tagged templates across the host bridge", () => {
  test("a host tag receives the cooked and raw strings with substitutions", async () => {
    let cooked: unknown
    let raw: unknown
    let substitution: unknown
    const runtime = Runtime.make({
      globals: () => ({
        tag: Host.fn(([strings, value]) => {
          cooked = strings
          raw = (strings as { raw?: unknown }).raw
          substitution = value
          return (strings as { raw: ReadonlyArray<string> }).raw[0]
        }),
      }),
    })

    expect(await value(runtime, "return tag`a\\n${42}b`")).toBe("a\\n")
    expect(cooked).toEqual(["a\n", "b"])
    expect(raw).toEqual(["a\\n", "b"])
    expect(substitution).toBe(42)
  })

  test("an invalid escape keeps its raw text across the host bridge", async () => {
    const runtime = Runtime.make({
      globals: () => ({
        tag: Host.fn(([strings]) => [
          (strings as ReadonlyArray<string | undefined>)[0] === undefined,
          (strings as { raw: ReadonlyArray<string> }).raw[0],
        ]),
      }),
    })

    expect(await value(runtime, "return tag`\\unicode`")).toEqual([true, "\\unicode"])
  })
})

describe("a host tag's raw strings across a suspend", () => {
  // The strings a call got, and how its `raw` is defined on them.
  const strings = (value: unknown) => [value, Object.getOwnPropertyDescriptor(value, "raw")]
  const tagged = [["a\n", "b"], { value: ["a\\n", "b"], writable: false, enumerable: false, configurable: false }]

  const suspended = async (program: Promised.Runtime.Program, started: Promise<void>) => {
    const running = program.run()
    await started
    const outcome = await program.suspend()
    await running
    if (!("state" in outcome)) throw new Error("expected a suspended run")
    return Promised.toBytes(outcome.state)
  }

  test("an idempotent tag that runs again on resume gets the same raw strings; a plain call none", async () => {
    const seen: Array<unknown> = []
    const started = Promise.withResolvers<void>()
    const make = (hang: boolean) =>
      Promised.Runtime.make({
        globals: () => ({
          wait: Promised.Host.fn(
            ([value]) => {
              seen.push(strings(value))
              if (seen.length === 2) started.resolve()
              return hang ? new Promise(() => {}) : 1
            },
            { type: "async", idempotent: true },
          ),
        }),
      })
    const program = make(true).program("const n = 1; return await Promise.all([wait`a\\n${n}b`, wait([n])])")
    const bytes = await suspended(program, started.promise)
    // Only the tag's strings carry their raw strings.
    const { records } = JSON.parse(new TextDecoder().decode(bytes)) as { records: Array<{ t: string }> }
    expect(records.filter((record) => record.t === "Array" && "r" in record)).toHaveLength(1)
    expect(await make(false).resume(bytes).run()).toMatchObject({ ok: true, value: [1, 1] })
    expect(seen).toEqual([tagged, [[1], undefined], tagged, [[1], undefined]])
  })

  test("a durable tag that waits again on resume gets the same raw strings", async () => {
    const seen: Array<unknown> = []
    const started = Promise.withResolvers<void>()
    const make = (hang: boolean) =>
      Promised.Runtime.make({
        globals: () => ({
          job: Promised.Host.durableFn({
            start: ([value]) => (seen.push(strings(value)), "d"),
            wait: (_, call) => {
              seen.push(strings(call.args[0]))
              started.resolve()
              return hang ? new Promise(() => {}) : 2
            },
            cancel: () => {},
          }),
        }),
      })
    const bytes = await suspended(make(true).program("const n = 1; return await job`a\\n${n}b`"), started.promise)
    expect(await make(false).resume(bytes).run()).toMatchObject({ ok: true, value: 2 })
    expect(seen).toEqual([tagged, tagged, tagged])
  })
})
