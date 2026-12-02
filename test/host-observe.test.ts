import { describe, expect, test } from "bun:test"
import { Context, Effect, Exit, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/effect/index.js"
import { HostDefect, HostWork, Interrupted, type Settled } from "../src/runtime/contract.js"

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
    const durable = Host.durableFn({ start: () => Effect.succeed("d"), wait: () => Effect.succeed(1), cancel: () => Effect.void })
    const namespace = Host.namespace({ keys: () => [], resolve: () => Host.missing("none") })
    // @ts-expect-error only Host.Fn is observed for now
    void (() => Host.observe(durable, {}))
    // @ts-expect-error only Host.Fn is observed for now
    void (() => Host.observe(namespace, {}))
    for (const other of [durable, namespace]) {
      expect(() => Host.observe(other as unknown as Host.Fn, {})).toThrow(TypeError)
    }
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

  test("a defect in a sync or async Fn is a failure to after and a located defect to the program", async () => {
    const events: Array<string> = []
    const after: Host.ObserveHooks["after"] = (_, ended) =>
      record(events, `${ended.status} ${ended.status === "failure" ? (ended.error as Error).message : ""}`)
    const runtime = Runtime.make({
      globals: () => ({
        syncDie: Host.observe(Host.fn(() => Effect.die(new Error("sync kaboom"))), { after }),
        asyncDie: Host.observe(Host.fn(() => Effect.die(new Error("async kaboom")), { type: "async" }), { after }),
      }),
    })
    for (const name of ["syncDie", "asyncDie"]) {
      expect(await run(runtime.execute(`\n${name}()`))).toMatchObject({
        ok: false,
        error: { kind: "ExecutionFailure", message: `Error: ${name === "syncDie" ? "sync" : "async"} kaboom\n    at <program>:2:1`, location: { line: 2, column: 1 } },
      })
    }
    expect(events).toEqual(["failure sync kaboom", "failure async kaboom"])
  })

  test("a rejected Promise from a sync or async Fn reaches after as a failure", async () => {
    const events: Array<string> = []
    const after: Host.ObserveHooks["after"] = (_, ended) =>
      record(events, `${ended.status} ${ended.status === "failure" ? (ended.error as Error).message : ""}`)
    const runtime = Runtime.make({
      globals: () => ({
        syncNope: Host.observe(Host.fn(() => Promise.reject(new Error("sync nope"))), { after }),
        asyncNope: Host.observe(Host.fn(() => Promise.reject(new Error("async nope")), { type: "async" }), { after }),
      }),
    })
    expect(await run(runtime.execute('try { await syncNope() } catch (e) { return e.message }'))).toMatchObject({
      ok: true,
      value: "sync nope",
    })
    expect(await run(runtime.execute('try { await asyncNope() } catch (e) { return e.message }'))).toMatchObject({
      ok: true,
      value: "async nope",
    })
    expect(events).toEqual(["failure sync nope", "failure async nope"])
  })

  test("a synchronous throw inside an async Fn is a failure with after and a located failure in the program", async () => {
    const events: Array<string> = []
    const thrower = Host.fn(() => {
      throw new Error("thrown async")
    }, { type: "async" })
    const runtime = Runtime.make({
      globals: () => ({
        thrower: Host.observe(thrower, {
          after: (_, ended) => record(events, `${ended.status} ${ended.status === "failure" ? (ended.error as Error).message : ""}`),
        }),
      }),
    })
    expect(await run(runtime.execute('try { await thrower() } catch (e) { return e.message }'))).toMatchObject({
      ok: true,
      value: "thrown async",
    })
    expect(await run(runtime.execute("\nthrower()"))).toMatchObject({
      ok: false,
      error: { kind: "ExecutionFailure", message: "Error: thrown async\n    at <program>:2:1", location: { line: 2, column: 1 } },
    })
    expect(events).toEqual(["failure thrown async", "failure thrown async"])
  })

  test("interrupting an async Fn reports interrupted to after", async () => {
    const events: Array<string> = []
    const hang = Host.fn(() => Effect.never, { type: "async" })
    const runtime = Runtime.make({
      globals: () => ({
        hang: Host.observe(hang, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status}`),
        }),
      }),
    })
    await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(runtime.execute("hang()"))
        yield* Effect.sleep(5)
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(events).toEqual(["before", "after interrupted"])
  })

  test("before-only and after-only hooks cover success, failure and a pending Promise", async () => {
    const events: Array<string> = []
    const ok = Host.fn(() => 1)
    const bad = Host.fn(() => {
      throw new Error("nope")
    })
    const later = Host.fn(() => Promise.resolve(2))
    const beforeOnly = (name: string) => ({ before: () => record(events, `before ${name}`) })
    const afterOnly = (name: string) => ({
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, `after ${name} ${ended.status}`),
    })
    const runtime = Runtime.make({
      globals: () => ({
        beforeOk: Host.observe(ok, beforeOnly("ok")),
        beforeBad: Host.observe(bad, beforeOnly("bad")),
        afterOk: Host.observe(ok, afterOnly("ok")),
        afterBad: Host.observe(bad, afterOnly("bad")),
        afterLater: Host.observe(later, afterOnly("later")),
        beforeLater: Host.observe(later, beforeOnly("later")),
      }),
    })
    expect(await run(runtime.execute("return [beforeOk(), afterOk(), await afterLater(), await beforeLater()]"))).toMatchObject({
      ok: true,
      value: [1, 1, 2, 2],
    })
    expect(await run(runtime.execute('try { beforeBad() } catch (e) { return e.message }'))).toMatchObject({
      ok: true,
      value: "nope",
    })
    expect(await run(runtime.execute('try { afterBad() } catch (e) { return e.message }'))).toMatchObject({
      ok: true,
      value: "nope",
    })
    expect(events).toEqual([
      "before ok",
      "after ok success",
      "after later success",
      "before later",
      "before bad",
      "after bad failure",
    ])
    expect(Host.observe(ok, { before: undefined, after: undefined })).toBe(ok)
  })

  test("an async before hook holds a call in flight, so a suspend fails until it ends", async () => {
    const started = Promise.withResolvers<void>()
    const release = Promise.withResolvers<void>()
    const slow = Host.fn(() => Effect.succeed("value"), { type: "async" })
    const runtime = Runtime.make({
      globals: () => ({
        slow: Host.observe(slow, {
          before: () =>
            Effect.promise(async () => {
              started.resolve()
              await release.promise
            }),
        }),
      }),
    })
    const program = runtime.program("return await slow()", { runId: "r" })
    const fiber = Effect.runFork(program.run())
    await started.promise
    const refused = await run(Effect.flip(program.suspend()))
    expect(refused).toBeInstanceOf(Runtime.SuspendError)
    expect(refused.running).toEqual([{ key: "r:0", path: "slow" }])
    release.resolve()
    expect(await run(Fiber.join(fiber))).toMatchObject({ ok: true, value: "value" })
  })

  test("hooks may need different services from the function and from each other", async () => {
    class Base extends Context.Service<Base, { readonly name: string }>()("Base") {}
    class Before extends Context.Service<Before, { readonly name: string }>()("Before") {}
    class After extends Context.Service<After, { readonly name: string }>()("After") {}
    const events: Array<string> = []
    const base = Host.fn(([n]: ReadonlyArray<number>) => Effect.map(Base, () => n * 2))
    const observed = Host.observe(base, {
      before: () => Effect.map(Before, (service) => void events.push(`before ${service.name}`)),
      after: () => Effect.map(After, (service) => void events.push(`after ${service.name}`)),
    })
    const later = Host.fn(() => Promise.resolve(4))
    const observedLater = Host.observe(later, {
      before: () => Effect.map(Before, (service) => void events.push(`before ${service.name}`)),
      after: () => Effect.map(After, (service) => void events.push(`after ${service.name}`)),
    })
    const typed: Host.Observed<typeof base, Before | After> = observed
    void typed
    const runtime = Runtime.make({ globals: () => ({ observed, observedLater }) })
    const effect = runtime.execute("return [observed(3), await observedLater()]")
    // @ts-expect-error Base, Before and After are all needed
    void (() => Effect.runPromise(effect))
    // @ts-expect-error After is needed too
    void (() => Effect.runPromise(Effect.provideService(effect, Base, { name: "base" })))
    expect(
      await run(
        Effect.provideService(
          Effect.provideService(Effect.provideService(effect, Base, { name: "base" }), Before, { name: "before" }),
          After,
          { name: "after" },
        ),
      ),
    ).toMatchObject({ ok: true, value: [6, 4] })
    expect(events).toEqual(["before before", "after after", "before before", "after after"])
  })

  test("nested observations run their hooks inside out", async () => {
    const events: Array<string> = []
    const hook = (name: string) => ({
      before: () => record(events, `${name} before`),
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, `${name} after ${ended.status}`),
    })
    const inner = Host.fn(([n]: ReadonlyArray<number>) => n * 2)
    const runtime = Runtime.make({ globals: () => ({ nested: Host.observe(Host.observe(inner, hook("inner")), hook("outer")) }) })
    expect(await run(runtime.execute("return nested(21)"))).toMatchObject({ ok: true, value: 42 })
    expect(events).toEqual(["outer before", "inner before", "inner after success", "outer after success"])
  })

  test("a hand-built Fn's HostWork settles with done, failure, a defect or an interruption", async () => {
    const made = (type: "sync" | "async", settled: Settled) =>
      new Host.Fn(() => new HostWork((_, done) => void done(settled)), type, false, undefined)
    const events: Array<string> = []
    const hook = {
      before: () => record(events, "before"),
      after: (_: Host.ObservedCall, ended: Host.CallResult) =>
        record(events, `after ${ended.status}${ended.status === "failure" ? ` ${(ended.error as Error).message}` : ""}`),
    }
    const runtime = Runtime.make({
      globals: () => ({
        done: Host.observe(made("sync", { ok: true, value: 1 }), hook),
        failed: Host.observe(made("sync", { ok: false, error: new Error("normal fail") }), hook),
        defective: Host.observe(made("async", { ok: false, error: new HostDefect(new Error("defective")) }), hook),
        interrupted: Host.observe(made("async", { ok: false, error: new Interrupted() }), hook),
      }),
    })
    expect(await run(runtime.execute("return done()"))).toMatchObject({ ok: true, value: 1 })
    expect(await run(runtime.execute("\nfailed()"))).toMatchObject({
      ok: false,
      error: { kind: "ExecutionFailure", message: "Error: normal fail\n    at <program>:2:1", location: { line: 2, column: 1 } },
    })
    expect(await run(runtime.execute("\ndefective()"))).toMatchObject({
      ok: false,
      error: { kind: "ExecutionFailure", message: "Error: defective\n    at <program>:2:1", location: { line: 2, column: 1 } },
    })
    const exit = await Effect.runPromiseExit(runtime.execute("interrupted()"))
    expect(Exit.isFailure(exit) && Exit.hasInterrupts(exit)).toBe(true)
    expect(events).toEqual([
      "before",
      "after success",
      "before",
      "after failure normal fail",
      "before",
      "after failure defective",
      "before",
      "after interrupted",
    ])
  })

  test("a sync Fn returning Effect.succeed(Promise) and a sync-thenable Fn returning a Promise give the program a promise", async () => {
    const events: Array<string> = []
    const after: Host.ObserveHooks["after"] = (_, ended) => record(events, `after ${ended.status} ${result(ended)?.value}`)
    const runtime = Runtime.make({
      globals: () => ({
        effectPromise: Host.observe(Host.fn(() => Effect.succeed(Promise.resolve(5))), { after }),
        thenable: Host.observe(Host.fn(([n]: ReadonlyArray<number>) => Promise.resolve(n), { type: "sync-thenable" }), {
          after,
        }),
      }),
    })
    expect(await run(runtime.execute("const p = effectPromise(); return [p instanceof Promise, await p]"))).toMatchObject({
      ok: true,
      value: [true, 5],
    })
    expect(await run(runtime.execute("const p = thenable(3); return [p instanceof Promise, await p]"))).toMatchObject({
      ok: true,
      value: [true, 3],
    })
    expect(events).toEqual(["after success 5", "after success 3"])
  })

  test("snapshot hooks keep an observed function's value through a suspend", async () => {
    const waiting = Promise.withResolvers<void>()
    const gate = Promise.withResolvers<void>()
    let encodes = 0
    let decodes = 0
    const makeWorker = (id: string) => Object.assign((msg: string) => `${id}:${msg}`, { id, close: () => `closed:${id}` })
    const make = (hang: boolean) =>
      Runtime.make({
        globals: () => ({
          spawn: Host.observe(
            Host.fn(([id]: ReadonlyArray<unknown>) => makeWorker(String(id)), {
              snapshot: {
                encode: (value) => {
                  encodes++
                  return { id: (value as { id: string }).id }
                },
                decode: (data) => {
                  decodes++
                  return makeWorker((data as { id: string }).id)
                },
              },
            }),
            { before: () => Effect.void },
          ),
          pause: Host.fn(
            () =>
              hang
                ? Effect.andThen(
                    Effect.sync(() => waiting.resolve()),
                    Effect.promise(() => gate.promise),
                  )
                : Effect.void,
            { type: "async", idempotent: true },
          ),
        }),
      })
    const program = make(true).program(
      ["const w = spawn('w7')", "const before = w('one')", "await pause()", "return [before, w('two'), w.close(), w.id]"].join(
        "\n",
      ),
    )
    const fiber = Effect.runFork(program.run())
    await waiting.promise
    const suspended = await run(program.suspend())
    expect(await run(Fiber.join(fiber))).toBe(suspended)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(await run(make(false).resume(toBytes(suspended.state)).run())).toMatchObject({
      ok: true,
      value: ["w7:one", "w7:two", "closed:w7", "w7"],
    })
    expect(encodes).toBeGreaterThan(0)
    expect(decodes).toBeGreaterThan(0)
  })

  test("an after hook on a synchronous throw finishes even when the run is interrupted", async () => {
    const events: Array<string> = []
    const started = Promise.withResolvers<void>()
    const throwing = Host.fn(() => {
      throw new Error("boom")
    })
    const runtime = Runtime.make({
      globals: () => ({
        throwing: Host.observe(throwing, {
          after: () =>
            Effect.gen(function* () {
              events.push("after start")
              started.resolve()
              yield* Effect.sleep(30)
              events.push("after end")
            }),
        }),
      }),
    })
    const fiber = Effect.runFork(runtime.execute("throwing()"))
    await started.promise
    await run(Fiber.interrupt(fiber))
    expect(events).toEqual(["after start", "after end"])
  })

  test("a Promise a sync Fn leaves pending is observed before its work starts", async () => {
    const rejections: Array<unknown> = []
    const listener = (reason: unknown) => rejections.push(reason)
    process.on("unhandledRejection", listener)
    try {
      const call: Host.Call = {
        key: "test:0",
        suspending: () => false,
        signal: new AbortController().signal,
        context: undefined,
      }
      const sync = Host.observe(Host.fn(() => Promise.reject(new Error("sync early"))), { after: () => Effect.void })
      const thenable = Host.observe(Host.fn(() => Promise.reject(new Error("thenable early")), { type: "sync-thenable" }), {
        after: () => Effect.void,
      })
      // Start each call's first work and keep the pending work it hands back, as the driver would, but never start it.
      await Promise.all(
        [sync, thenable].map(
          (fn) =>
            new Promise<void>((resolve) => {
              const work = fn.run([], call) as HostWork
              work.start(undefined, () => resolve())
            }),
        ),
      )
      await Bun.sleep(20)
      expect(rejections).toEqual([])
    } finally {
      process.off("unhandledRejection", listener)
    }
  })
})
