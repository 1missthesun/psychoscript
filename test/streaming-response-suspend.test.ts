import { describe, expect, test } from "bun:test"
import { Host, Runtime, StreamingResponse, toBytes } from "../src/index.js"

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

type HostReader = {
  readonly read: () => Promise<{ readonly done: boolean; readonly value?: Uint8Array }>
  readonly cancel: (reason?: unknown) => Promise<void>
  readonly releaseLock: () => void
  readonly closed: Promise<undefined>
}

type HostBody = {
  readonly getReader?: (options?: unknown) => HostReader
  readonly cancel?: (reason?: unknown) => Promise<void>
}

const chunked = (parts: ReadonlyArray<string>, hooks?: { pulls?: Array<number>; cancelled?: Array<unknown>; failAt?: number }) => {
  const encoder = new TextEncoder()
  let index = 0
  return new Response(
    new ReadableStream<Uint8Array>(
      {
        pull(controller) {
          const at = index++
          hooks?.pulls?.push(at)
          if (hooks?.failAt === at) {
            controller.error(new Error("boom"))
            return
          }
          if (at < parts.length) controller.enqueue(encoder.encode(parts[at]!))
          else controller.close()
        },
        cancel(reason) {
          hooks?.cancelled?.push(reason)
        },
      },
      { highWaterMark: 0 },
    ),
  )
}

describe("a StreamingResponse passed back to a host function", () => {
  test("streams chunks via body.getReader and clears the suspend block once drained", async () => {
    const pulls: Array<number> = []
    const seen: Array<{ text: string; pulls: number }> = []
    const meta: Record<string, unknown> = {}
    const waiting = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(chunked(["hel", "lo"], { pulls }))),
        sink: Host.fn(
          async ([value]) => {
            const body = (value as { readonly body: HostBody }).body
            const getReader = body.getReader!
            meta.name = getReader.name
            meta.length = getReader.length
            const reader = getReader()
            meta.keys = Object.keys(reader)
            meta.sameClosed = reader.closed === reader.closed
            const decoder = new TextDecoder()
            while (true) {
              const step = await reader.read()
              if (step.done) break
              seen.push({ text: decoder.decode(step.value), pulls: pulls.length })
            }
            await reader.closed
            return seen.length
          },
          { type: "async", takesFunctions: true },
        ),
        wait: Host.fn(
          () => {
            waiting.resolve()
            return release.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = runtime.program(
      "const r = await get(); const count = await sink(r); await wait(); return [count, r.status, r.bodyUsed]",
      { runId: "r" },
    )
    const running = program.run()
    await waiting.promise
    expect(meta).toEqual({ name: "getReader", length: 0, keys: ["read", "cancel", "releaseLock"], sameClosed: true })
    expect(seen).toEqual([
      { text: "hel", pulls: 1 },
      { text: "lo", pulls: 2 },
    ])
    const suspended = await program.suspend()
    expect(suspended).toMatchObject({ ok: "suspended" })
    expect(await running).toBe(suspended)
  })

  test("clears the suspend block when the host cancels a reader taken from r.body", async () => {
    const cancelled: Array<unknown> = []
    const waiting = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(chunked(["a", "b"], { cancelled }))),
        abort: Host.fn(
          async ([body]) => {
            const reader = (body as HostBody).getReader!()
            await reader.cancel("stop")
          },
          { type: "async", takesFunctions: true },
        ),
        wait: Host.fn(
          () => {
            waiting.resolve()
            return release.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = runtime.program("const r = await get(); await abort(r.body); await wait(); return r.status", {
      runId: "r",
    })
    const running = program.run()
    await waiting.promise
    expect(cancelled).toEqual(["stop"])
    const suspended = await program.suspend()
    expect(suspended).toMatchObject({ ok: "suspended" })
    expect(await running).toBe(suspended)
  })

  test("stays live after a partial read, supports releaseLock, and ignores a rejected cancel", async () => {
    const waiting = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(chunked(["hel", "lo"]))),
        peek: Host.fn(
          async ([body]) => {
            const reader = (body as HostBody).getReader!()
            const first = await reader.read()
            reader.releaseLock()
            let cancelError = ""
            try {
              await reader.cancel("late")
            } catch (error) {
              cancelError = (error as Error).name
            }
            return [new TextDecoder().decode(first.value), cancelError]
          },
          { type: "async", takesFunctions: true },
        ),
        wait: Host.fn(
          () => {
            waiting.resolve()
            return release.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = runtime.program(
      `const r = await get()
       const first = await peek(r.body)
       const locked = r.body.locked
       const used = r.bodyUsed
       await wait()
       const reader = r.body.getReader()
       const second = await reader.read()
       return [first, locked, used, new TextDecoder().decode(second.value)]`,
      { runId: "r" },
    )
    const running = program.run()
    await waiting.promise
    await expect(program.suspend()).rejects.toMatchObject({
      name: "SuspendError",
      message: "The run can't be suspended while it holds a response from get whose body is still live.",
    })
    release.resolve(1)
    expect(await running).toMatchObject({ ok: true, value: [["hel", "TypeError"], false, true, "lo"] })
  })

  test("stays live when a host read errors", async () => {
    const waiting = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(chunked(["a", "b"], { failAt: 1 }))),
        drain: Host.fn(
          async ([body]) => {
            const reader = (body as HostBody).getReader!()
            await reader.read()
            try {
              await reader.read()
              return "ok"
            } catch (error) {
              return (error as Error).message
            }
          },
          { type: "async", takesFunctions: true },
        ),
        wait: Host.fn(
          () => {
            waiting.resolve()
            return release.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = runtime.program("const r = await get(); const err = await drain(r.body); await wait(); return [err, r.status]", {
      runId: "r",
    })
    const running = program.run()
    await waiting.promise
    await expect(program.suspend()).rejects.toMatchObject({ name: "SuspendError" })
    release.resolve(1)
    expect(await running).toMatchObject({ ok: true, value: ["boom", 200] })
  })

  test("enforces default-mode options and body.locked on the host", async () => {
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(new Response("hi"))),
        empty: Host.fn(async () => new StreamingResponse(new Response(null, { status: 204 }))),
        check: Host.fn(
          ([body]) => {
            const getReader = (body as HostBody).getReader!
            const out: Array<unknown> = []
            for (const option of [undefined, null, {}, { mode: undefined }, { mode: "byob" }, { mode: "default" }]) {
              try {
                const reader = getReader(option)
                reader.releaseLock()
                out.push("ok")
              } catch (error) {
                out.push([error instanceof TypeError, (error as Error).message])
              }
            }
            const held = getReader()
            try {
              getReader()
            } catch (error) {
              out.push([error instanceof TypeError, (error as Error).message])
            }
            held.releaseLock()
            return out
          },
          { takesFunctions: true },
        ),
        tryLock: Host.fn(
          ([body]) => {
            try {
              ;(body as HostBody).getReader!()
              return "ok"
            } catch (error) {
              return [error instanceof TypeError, (error as Error).message]
            }
          },
          { takesFunctions: true },
        ),
        isNullBody: Host.fn(([res]) => (res as { readonly body: unknown }).body === null, { takesFunctions: true }),
      }),
    })
    const result = await runtime.execute(`
      const r = await get()
      const opts = check(r.body)
      const vmReader = r.body.getReader()
      const whileVmLocked = tryLock(r.body)
      vmReader.releaseLock()
      return [opts, whileVmLocked, r.body.locked, isNullBody(await empty())]
    `)
    expect(result).toMatchObject({
      ok: true,
      value: [
        [
          "ok",
          "ok",
          "ok",
          "ok",
          [true, "Only the default stream reader is supported."],
          [true, "Only the default stream reader is supported."],
          [true, "ReadableStream is locked."],
        ],
        [true, "ReadableStream is locked."],
        false,
        true,
      ],
    })
  })

  test("does not expose body.getReader when takesFunctions is false", async () => {
    const strict = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(new Response("hi"))),
        take: Host.fn(() => true),
      }),
    })
    const strictResult = await strict.execute("const r = await get(); return take(r.body.getReader)")
    expect(strictResult).toMatchObject({ ok: false })

    const dropping = Runtime.make({
      translate: { functions: "drop" },
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(new Response("hi"))),
        inspect: Host.fn(([body]) => [Object.keys(body as object), (body as HostBody).getReader === undefined]),
      }),
    })
    expect(await dropping.execute("const r = await get(); return inspect(r.body)")).toMatchObject({
      ok: true,
      value: [[], true],
    })
  })

  test("blocks suspend while an idempotent async call holds body.getReader", async () => {
    const entered = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(new Response("hi"))),
        hold: Host.fn(
          () => {
            entered.resolve()
            return release.promise
          },
          { type: "async", idempotent: true, takesFunctions: true },
        ),
      }),
    })
    const program = runtime.program("return await hold((await get()).body.getReader)", { runId: "r" })
    const running = program.run()
    await entered.promise
    await expect(program.suspend()).rejects.toMatchObject({ name: "SuspendError" })
    release.resolve(7)
    expect(await running).toMatchObject({ ok: true, value: 7 })
  })

  test("keeps getReader's cached closed promise and suspend guard when echoed back to the VM", async () => {
    const waiting = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const runtime = Runtime.make({
      globals: () => ({
        get: Host.fn(async () => new StreamingResponse(new Response("hi"))),
        echo: Host.fn(([value]) => value, { takesFunctions: true }),
        wait: Host.fn(
          () => {
            waiting.resolve()
            return release.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = runtime.program(
      `const getReader = echo((await get()).body).getReader
       await wait()
       const reader = getReader()
       const same = reader.closed === reader.closed
       const first = await reader.read()
       const last = await reader.read()
       await reader.closed
       return [same, new TextDecoder().decode(first.value), last.done]`,
      { runId: "r" },
    )
    const running = program.run()
    await waiting.promise
    await expect(program.suspend()).rejects.toMatchObject({
      name: "SuspendError",
      message: "The run can't be suspended while it holds a response from get whose body is still live.",
    })
    release.resolve(1)
    expect(await running).toMatchObject({ ok: true, value: [true, "hi", true] })
  })

  test("marks body.getReader as lost across idle session save/restore", async () => {
    const runtime = Runtime.make({
      translate: { functions: "drop" },
      globals: () => ({
        get: Host.fn(() => new StreamingResponse(new Response("hi"))),
        hasReader: Host.fn(([body]) => typeof (body as HostBody).getReader === "function", { takesFunctions: true }),
      }),
    })
    const session = runtime.experimental.session()
    expect(await session.eval("const r = get(); hasReader(r.body)")).toMatchObject({ ok: true, value: true })
    const restored = runtime.experimental.restore(toBytes(session.save()))
    expect(await restored.eval("r.body.getReader()")).toMatchObject({ ok: false })
    expect(await restored.eval("hasReader(r.body)")).toMatchObject({ ok: true, value: false })
  })
})
