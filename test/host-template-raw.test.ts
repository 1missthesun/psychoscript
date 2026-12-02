import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import { Host, Runtime } from "../src/effect/index.js"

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
