import { describe, expect, test } from "bun:test"
import { Context, Effect, Fiber } from "effect"
import { Host, Runtime } from "../src/effect/index.js"
import { HostWork } from "../src/runtime/contract.js"

const run = <A, E>(effect: Effect.Effect<A, E, never>) => Effect.runPromise(effect)

// A hook that records its event, so the order of a call's life is visible.
const record = (events: Array<string>, event: string) => Effect.sync(() => void events.push(event))

const result = (value: unknown) =>
  value !== null && typeof value === "object" && "status" in value
    ? (value as { readonly status: string; readonly value?: unknown })
    : undefined

describe("Host.observe for Fn", () => {
  test("with no hooks it is the function itself", () => {
    const fn = Host.fn(() => 1)
    expect(Host.observe(fn, {})).toBe(fn)
  })

  test("the observed function requires its hooks' services, and only Fn is observed", () => {
    class Audit extends Context.Service<Audit, { readonly log: (event: string) => void }>()("Audit") {}
    const observed = Host.observe(Host.fn(() => 1), {
      before: () => Effect.map(Audit, (audit) => audit.log("before")),
    })
    const runtime = Runtime.make({ globals: () => ({ value: observed }) })
    const effect = runtime.execute("value()")
    // @ts-expect-error Audit is the hook's service, so the runtime needs it
    void (() => Effect.runPromise(effect))
    void Effect.runPromise(Effect.provideService(effect, Audit, { log: () => {} }))
    // @ts-expect-error only Host.Fn is observed for now
    void (() => Host.observe(Host.durableFn({ start: () => Effect.succeed("d"), wait: () => Effect.succeed(1), cancel: () => Effect.void }), {}))
  })

  test("before runs before a sync call, which blocks through it, and after sees its value", async () => {
    const events: Array<string> = []
    const keys: Array<string> = []
    const double = Host.fn(([n]: ReadonlyArray<number>) => n * 2)
    const runtime = Runtime.make({
      globals: () => ({
        double: Host.observe(double, {
          before: (call) =>
            Effect.sync(() => {
              keys.push(call.key)
              events.push(`before ${call.args[0]} path:${call.path.length}`)
            }),
          after: (call, ended) =>
            Effect.sync(() => {
              keys.push(call.key)
              events.push(`after ${ended.status} ${result(ended)?.value}`)
            }),
        }),
      }),
    })
    expect(await run(runtime.execute("return double(21) + 1"))).toMatchObject({ ok: true, value: 43 })
    expect(events).toEqual(["before 21 path:0", "after success 42"])
    expect(keys).toHaveLength(2)
    expect(keys[0]).toBe(keys[1])
  })

  test("before and after surround an async call", async () => {
    const events: Array<string> = []
    const double = Host.fn(async ([n]: ReadonlyArray<number>) => n * 2, { type: "async" })
    const runtime = Runtime.make({
      globals: () => ({
        double: Host.observe(double, {
          before: (call) => record(events, `before ${call.args[0]}`),
          after: (_, ended) => record(events, `after ${ended.status} ${result(ended)?.value}`),
        }),
      }),
    })
    expect(await run(runtime.execute("return await double(21)"))).toMatchObject({ ok: true, value: 42 })
    expect(events).toEqual(["before 21", "after success 42"])
  })

  test("a failing before stops the call with its error, and after does not run", async () => {
    const events: Array<string> = []
    const sync = Host.fn(() => {
      events.push("sync call")
      return 1
    })
    const async = Host.fn(async () => {
      events.push("async call")
      return 1
    }, { type: "async" })
    const hooks = {
      before: (call: Host.ObservedCall) => {
        events.push(`before ${call.args[0]}`)
        return call.args[0] === "deny" ? Effect.fail(new Error(`${call.args[0]} denied`)) : Effect.void
      },
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, `after ${ended.status}`),
    }
    const runtime = Runtime.make({
      globals: () => ({ sync: Host.observe(sync, hooks), async: Host.observe(async, hooks) }),
    })
    expect(
      await run(runtime.execute('try { sync("deny") } catch (e) { return e.message }')),
    ).toMatchObject({ ok: true, value: "deny denied" })
    expect(
      await run(runtime.execute('try { await async("deny") } catch (e) { return e.message }')),
    ).toMatchObject({ ok: true, value: "deny denied" })
    expect(events).toEqual(["before deny", "before deny"])
  })

  test("a synchronous throw fails with the original error and its own data, and after sees it", async () => {
    class Handle {}
    const events: Array<string> = []
    let seen: unknown
    const cause = Object.assign(new Error("ENOENT: no such file or directory, open 'x'"), {
      code: "ENOENT",
      errno: -2,
      path: "x",
      detail: { retried: true },
      handle: new Handle(),
    })
    const thrown = new Error("open failed", { cause })
    const open = Host.fn(() => {
      throw thrown
    })
    const runtime = Runtime.make({
      globals: () => ({
        open: Host.observe(open, {
          after: (_, ended) =>
            Effect.sync(() => {
              seen = ended
              events.push(ended.status)
            }),
        }),
      }),
    })
    expect(
      await run(
        runtime.execute(
          `try { open() } catch (e) {
            const c = e.cause
            return [e.message, Object.keys(e), c instanceof Error, c.code, c.errno, c.path, c.detail, c.stack]
          }`,
        ),
      ),
    ).toMatchObject({
      ok: true,
      value: ["open failed", [], true, "ENOENT", -2, "x", { retried: true }, "Error: ENOENT: no such file or directory, open 'x'"],
    })
    expect(events).toEqual(["failure"])
    expect(seen).toMatchObject({ status: "failure", error: thrown })
  })

  test("a sync call that returns a Promise gives the program a promise at once, and after waits for it", async () => {
    const events: Array<string> = []
    let release: (value: number) => void = () => {}
    const slow = Host.fn(
      () =>
        new Promise<number>((resolve) => {
          events.push("call")
          release = resolve
        }),
    )
    const runtime = Runtime.make({
      globals: () => ({
        slow: Host.observe(slow, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status} ${result(ended)?.value}`),
        }),
      }),
    })
    const [early, outcome] = await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(
          runtime.execute("const p = slow(); return [p instanceof Promise, await p]"),
        )
        yield* Effect.sleep(5)
        const early = [...events]
        release(7)
        return [early, yield* Fiber.join(fiber)] as const
      }),
    )
    expect(early).toEqual(["before", "call"])
    expect(outcome).toMatchObject({ ok: true, value: [true, 7] })
    expect(events).toEqual(["before", "call", "after success 7"])
  })

  test("a sync call whose Promise never settles leaves the program running, and ending the run interrupts it", async () => {
    const events: Array<string> = []
    const forever = Host.fn(() => new Promise(() => {}))
    const runtime = Runtime.make({
      globals: () => ({
        forever: Host.observe(forever, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status}`),
        }),
      }),
    })
    expect(await run(runtime.execute('forever(); return "done"'))).toMatchObject({ ok: true, value: "done" })
    expect(events).toEqual(["before", "after interrupted"])
  })

  test("an Effect result fires after on its exit", async () => {
    const events: Array<string> = []
    const hooks = {
      before: () => record(events, "before"),
      after: (_: Host.ObservedCall, ended: Host.CallResult) =>
        record(events, `after ${ended.status} ${result(ended)?.value ?? ""}`),
    }
    const value = Host.fn(() => Effect.succeed(3))
    const fail = Host.fn(() => Effect.fail(new Error("nope")))
    const hang = Host.fn(() => Effect.never)
    const runtime = Runtime.make({
      globals: () => ({
        value: Host.observe(value, hooks),
        fail: Host.observe(fail, hooks),
        hang: Host.observe(hang, hooks),
      }),
    })
    expect(await run(runtime.execute("return value() + 1"))).toMatchObject({ ok: true, value: 4 })
    expect(
      await run(runtime.execute('try { fail() } catch (e) { return e.message }')),
    ).toMatchObject({ ok: true, value: "nope" })
    await Effect.runPromise(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(runtime.execute("hang()"))
        yield* Effect.sleep(5)
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(events).toEqual([
      "before",
      "after success 3",
      "before",
      "after failure ",
      "before",
      "after interrupted ",
    ])
  })

  test("a sync call whose Effect yields an Effect gives the program a promise, and after waits for the inner Effect", async () => {
    const events: Array<string> = []
    const later = Host.fn(() => Effect.succeed(Effect.succeed(5)))
    const runtime = Runtime.make({
      globals: () => ({
        later: Host.observe(later, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status} ${result(ended)?.value}`),
        }),
      }),
    })
    expect(await run(runtime.execute("const p = later(); return [p instanceof Promise, await p]"))).toMatchObject({
      ok: true,
      value: [true, 5],
    })
    expect(events).toEqual(["before", "after success 5"])
  })

  test("a suspend fires no after, and a resumed idempotent call fires before again and after once", async () => {
    const events: Array<string> = []
    const keys: Array<string> = []
    let attempts = 0
    const step = Host.fn(
      () =>
        Effect.suspend(() => (attempts++ === 0 ? Effect.never : Effect.succeed("ok"))),
      { type: "async", idempotent: true },
    )
    const runtime = Runtime.make({
      globals: () => ({
        step: Host.observe(step, {
          before: (call) =>
            Effect.sync(() => {
              keys.push(call.key)
              events.push("before")
            }),
          after: (call, ended) =>
            Effect.sync(() => {
              keys.push(call.key)
              events.push(`after ${ended.status}`)
            }),
        }),
      }),
    })
    const program = runtime.program("return await step()", { runId: "r" })
    const [outcome, suspended] = await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(program.run())
        yield* Effect.sleep(5)
        const suspended = yield* program.suspend()
        return [yield* Fiber.join(fiber), suspended] as const
      }),
    )
    expect(outcome).toBe(suspended)
    expect(events).toEqual(["before"])
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(await run(runtime.resume(suspended.state).run())).toMatchObject({ ok: true, value: "ok" })
    expect(events).toEqual(["before", "before", "after success"])
    expect(new Set(keys).size).toBe(1)
  })

  test("every option stays the function's own", async () => {
    const events: Array<string> = []
    const read = () => "read"
    function given(_a: unknown, _b: unknown) {
      return 0
    }
    const call = Host.fn(([n]: ReadonlyArray<number>) => ({ n }), {
      type: "sync-thenable",
      constructible: true,
      source: given,
      properties: {
        start: Host.fn(() => "started"),
        stop: Host.fn(() => "stopped"),
      },
    })
    const take = Host.fn(([value]: ReadonlyArray<unknown>) => value === read, { takesFunctions: true })
    const runtime = Runtime.make({
      globals: () => ({
        thing: Host.observe(call, { before: () => record(events, "before") }),
        open: Host.fn(() => ({ read })),
        take: Host.observe(take, { before: () => record(events, "before") }),
      }),
    })
    expect(
      await run(
        runtime.execute(`const value = await thing(1)
          const names = Object.keys(thing)
          const built = new thing(2)
          return [value.n, names, built.n, thing.name, thing.length, thing.start(), thing.stop(), take(open().read)]`),
      ),
    ).toMatchObject({
      ok: true,
      value: [1, ["start", "stop"], 2, "given", 2, "started", "stopped", true],
    })
    expect(Host.observe(call, {})).toBe(call)
    const observed = Host.observe(call, { before: () => Effect.void })
    expect(observed).not.toBe(call)
    expect(observed.type).toBe("sync-thenable")
    expect(observed.constructible).toBe(true)
    expect(observed.takesFunctions).toBe(false)
    expect(observed.source).toBe(given)
    expect(observed.properties).toBe(call.properties)
  })

  test("a hand-built Fn's HostWork whose stop throws interrupts the run, and after reports it once", async () => {
    const events: Array<string> = []
    const work = new HostWork(() => () => {
      throw new Error("stop failed")
    })
    const slow = new Host.Fn(() => work, "async", false, undefined)
    const runtime = Runtime.make({
      globals: () => ({
        slow: Host.observe(slow, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status}`),
        }),
      }),
    })
    await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(runtime.execute("slow()"))
        yield* Effect.sleep(5)
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(events).toEqual(["before", "after interrupted"])
  })

  test("observing does not change the snapshot's host identity", async () => {
    const snapshot = { encode: (value: unknown) => value, decode: (data: unknown) => data }
    const hold = Host.fn(() => new Promise(() => {}), { type: "async", idempotent: true, snapshot })
    const suspendWith = async (fn: Host.Fn) => {
      const runtime = Runtime.make({ globals: () => ({ hold: fn }) })
      const program = runtime.program("return await hold()", { runId: "r" })
      const outcome = await run(
        Effect.gen(function* () {
          const fiber = yield* Effect.forkChild(program.run())
          yield* Effect.sleep(5)
          const suspended = yield* program.suspend()
          yield* Fiber.join(fiber)
          return suspended
        }),
      )
      if (!("state" in outcome)) throw new Error("expected a suspended run")
      return outcome.state.header.hosts
    }
    expect(await suspendWith(Host.observe(hold, { before: () => Effect.void }))).toBe(await suspendWith(hold))
  })

  test("a hand-built Fn's HostWork settles once, and its cleanup waits for the work's done", async () => {
    const events: Array<string> = []
    let finished = false
    const work = new HostWork((_, done) => () => {
      setTimeout(() => {
        finished = true
        done({ ok: true, value: "late" })
      }, 5)
    })
    const slow = new Host.Fn(
      () => {
        events.push("call")
        return work
      },
      "async",
      false,
      undefined,
    )
    const runtime = Runtime.make({
      globals: () => ({
        slow: Host.observe(slow, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status}`),
        }),
      }),
    })
    expect(await run(runtime.execute('slow(); return "done"'))).toMatchObject({ ok: true, value: "done" })
    expect(finished).toBe(true)
    expect(events).toEqual(["before", "call", "after interrupted"])
  })
})
