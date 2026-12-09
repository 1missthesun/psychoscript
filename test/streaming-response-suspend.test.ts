import { describe, expect, test } from "bun:test"
import { Host, Runtime, StreamingResponse } from "../src/index.js"

// A StreamingResponse refuses a suspend exactly while the state the suspend would save still reaches
// it with a body that can deliver data: what the program dropped or read never blocks, whatever the collector did.

const start = (code: string) => {
  const waiting = Promise.withResolvers<void>()
  const release = Promise.withResolvers<number>()
  const runtime = Runtime.make({
    globals: () => ({
      get: Host.fn(async () => new StreamingResponse(new Response("hello"))),
      wait: Host.fn(
        () => {
          waiting.resolve()
          return release.promise
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  const program = runtime.program(code, { runId: "r" })
  return {
    program,
    running: program.run(),
    waiting: waiting.promise,
    release: () => release.resolve(1),
  }
}

// What the program holds, its code, what the run returns once let go on, and the call the held response came from.
const blocking: ReadonlyArray<readonly [string, string, unknown, string]> = [
  ["the response", "const response = await get(); await wait(); return await response.text()", "hello", "get"],
  ["only its body", "const body = (await get()).body; await wait(); return body.locked", false, "get"],
  [
    "only a reader",
    "const reader = (await get()).body.getReader(); await wait(); return (await reader.read()).value.length",
    5,
    "get",
  ],
  [
    "only an iterator",
    "const it = (await get()).body[Symbol.asyncIterator](); await wait(); return (await it.next()).value.length",
    5,
    "get",
  ],
  [
    "a clone of a response it read",
    "const response = await get(); const copy = response.clone(); await response.text(); await wait(); return await copy.text()",
    "hello",
    "get.clone",
  ],
  [
    "a response whose text() a reader's lock rejected",
    "const response = await get(); const reader = response.body.getReader(); try { await response.text() } catch {} await wait(); return (await reader.read()).value.length",
    5,
    "get",
  ],
  [
    "a reader it read part of",
    "const reader = (await get()).body.getReader(); const first = await reader.read(); await wait(); return [first.value.length, (await reader.read()).done]",
    [5, true],
    "get",
  ],
]

const saving = [
  ["dropped the response", "await get(); await wait(); return 1"],
  ["read the response", "const response = await get(); await response.text(); await wait(); return response.status"],
  ["kept only the response's data", "const { status } = await get(); await wait(); return status"],
  ["read invalid JSON", "const response = await get(); try { await response.json() } catch {} await wait(); return 1"],
  [
    "drained the body with a reader it still holds",
    "const reader = (await get()).body.getReader(); while (!(await reader.read()).done) {} await wait(); return typeof reader.read",
  ],
  [
    "read the whole body with for await",
    "const response = await get(); let n = 0; for await (const chunk of response.body) n += chunk.length; await wait(); return [n, response.bodyUsed]",
  ],
  [
    "cancelled the body",
    "const response = await get(); await response.body.cancel(); await wait(); return response.status",
  ],
] as const

describe("a StreamingResponse a suspend would lose", () => {
  test.each(blocking)("refuses while the program holds %s, and the run goes on", async (_, code, expected, from) => {
    const run = start(code)
    await run.waiting
    await expect(run.program.suspend()).rejects.toMatchObject({
      name: "SuspendError",
      message: `The run can't be suspended while it holds a response from ${from} whose body is still live.`,
    })
    run.release()
    expect(await run.running).toMatchObject({ ok: true, value: expected })
  })

  test.each(saving)("saves a run that %s", async (_, code) => {
    const run = start(code)
    await run.waiting
    const suspended = await run.program.suspend()
    expect(suspended).toMatchObject({ ok: "suspended" })
    expect(await run.running).toBe(suspended)
  })

  test.each([
    ["refuses", "const kept = await get(); null", true],
    ["saves", "await get(); null", false],
  ] as const)("%s a session's suspend after an earlier cell ran `%s`", async (_, first, refused) => {
    const waiting = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(new Response("hello"))),
        wait: Host.fn(
          () => {
            waiting.resolve()
            return release.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const session = runtime.experimental.session()
    expect(await session.eval(first)).toMatchObject({ ok: true })
    const program = session.program("return await wait()")
    const running = program.run()
    await waiting.promise
    if (refused) {
      await expect(program.suspend()).rejects.toMatchObject({
        message: "The session can't be suspended while it holds a response from get whose body is still live.",
      })
      release.resolve(1)
      expect(await running).toMatchObject({ ok: true, value: 1 })
      return
    }
    expect(await program.suspend()).toMatchObject({ ok: "suspended" })
  })
})
