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

// Forces full collections over a few turns until `gone` holds (Bun's collector scans the stack conservatively, so a
// stale slot or a timer the run left can keep an object a few more rounds). Returns whether it held.
const collect = async (gone: () => boolean) => {
  for (let i = 0; i < 50; i++) {
    await Bun.sleep(5)
    Bun.gc(true)
    if (gone()) return true
  }
  return gone()
}

describe("Host.observe for Fn", () => {
  test("with no hooks it is the function itself", () => {
    const fn = Host.fn(() => 1)
    expect(Host.observe(fn, {})).toBe(fn)
  })

  test("the observed function requires its hooks' services, and every kind keeps its kind", () => {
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
    const observedDurable: Host.DurableFn = Host.observe(durable, {})
    const observedNamespace: Host.Namespace = Host.observe(namespace, {})
    const observedPlain: Host.Fn = Host.observe(([n]: ReadonlyArray<number>) => n, {})
    void observedDurable
    void observedNamespace
    void observedPlain
    // A union argument is observed as the union of what each kind observes.
    const either: Host.Fn | Host.DurableFn = Math.random() > 0.5 ? Host.fn(() => 1) : durable
    const observedEither: Host.Observed<Host.Fn | Host.DurableFn, never> = Host.observe(either, {})
    void observedEither
    // With no hooks it is the value itself.
    expect(Host.observe(durable, {})).toBe(durable)
    expect(Host.observe(namespace, {})).toBe(namespace)
  })

  test("before runs before a sync call, which blocks through it, and after sees its value", async () => {
    const events: Array<string> = []
    const keys: Array<string> = []
    const calls: Array<Host.ObservedCall> = []
    const double = Host.fn(([n]: ReadonlyArray<number>) => n * 2)
    const runtime = Runtime.make({
      globals: () => ({
        double: Host.observe(double, {
          before: (call) =>
            Effect.sync(() => {
              keys.push(call.key)
              calls.push(call)
              events.push(`before ${call.args[0]} path:${call.path.length}`)
            }),
          after: (call, ended) =>
            Effect.sync(() => {
              keys.push(call.key)
              calls.push(call)
              events.push(`after ${ended.status} ${result(ended)?.value}`)
            }),
        }),
      }),
    })
    expect(await run(runtime.execute("return double(21) + 1"))).toMatchObject({ ok: true, value: 43 })
    expect(events).toEqual(["before 21 path:0", "after success 42"])
    expect(keys).toHaveLength(2)
    expect(keys[0]).toBe(keys[1])
    expect(calls[1]).toBe(calls[0])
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
    // Its members are observed too, in the same order.
    expect(Object.keys(observed.properties!)).toEqual(["start", "stop"])
    expect(observed.properties!.start).toBeInstanceOf(Host.Fn)
    expect(observed.properties!.start).not.toBe(call.properties!.start)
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
    const hold = Host.fn(() => new Promise(() => {}), {
      type: "async",
      idempotent: true,
      snapshot,
      properties: { start: Host.fn(() => 1) },
    })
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


describe("Host.observe for DurableFn", () => {
  // Waits for an event to show up, so a test does not race the run.
  const until = (check: () => boolean) =>
    Effect.gen(function* () {
      for (let at = 0; at < 250 && !check(); at++) yield* Effect.sleep(2)
      return check()
    })

  const shown = (ended: Host.CallResult) =>
    ended.status === "success" ? String(ended.value) : ended.status === "failure" ? (ended.error as Error).message : ""

  test("before runs once before start, never on a resume, and after runs once when the resumed wait ends", async () => {
    const events: Array<string> = []
    const keys: Array<string> = []
    let beforeCall: Host.ObservedCall | undefined
    let afterCall: Host.ObservedCall | undefined
    let release: (value: string) => void = () => {}
    const make = () =>
      Runtime.make({
        globals: () => ({
          job: Host.observe(
            Host.durableFn<{ id: number }>({
              start: ([n], call) =>
                Effect.sync(() => {
                  events.push(`start ${n} ${call.key}`)
                  return { id: Number(n) }
                }),
              wait: (data, call) =>
                Effect.sync(() => {
                  events.push(`wait ${data.id} ${call.args[0]} ${call.key}`)
                  return new Promise<string>((resolve) => (release = resolve))
                }),
              cancel: () => Effect.sync(() => void events.push("cancel")),
            }),
            {
              before: (call) =>
                Effect.sync(() => {
                  keys.push(call.key)
                  beforeCall = call
                  events.push(`before ${call.args[0]} path:${call.path.length}`)
                }),
              after: (call, ended) =>
                Effect.sync(() => {
                  keys.push(call.key)
                  afterCall = call
                  events.push(`after ${ended.status} ${shown(ended)}`)
                }),
            },
          ),
        }),
      })
    const program = make().program("return await job(7)", { runId: "r" })
    const fiber = Effect.runFork(program.run())
    expect(await run(until(() => events.some((event) => event.startsWith("wait"))))).toBe(true)
    const suspended = await run(program.suspend())
    expect(await run(Fiber.join(fiber))).toBe(suspended)
    expect(events.filter((event) => event.startsWith("before"))).toEqual(["before 7 path:0"])
    expect(events).not.toContain("cancel")
    expect(events.some((event) => event.startsWith("after"))).toBe(false)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    const resumed = Effect.runFork(make().resume(toBytes(suspended.state)).run())
    expect(await run(until(() => events.filter((event) => event.startsWith("wait")).length === 2))).toBe(true)
    release("done")
    expect(await run(Fiber.join(resumed))).toMatchObject({ ok: true, value: "done" })
    expect(events.filter((event) => event.startsWith("before"))).toEqual(["before 7 path:0"])
    expect(events.filter((event) => event.startsWith("after"))).toEqual(["after success done"])
    expect(new Set(keys).size).toBe(1)
    expect(events[0]).toBe("before 7 path:0")
    // No start ran in the resumed runtime, so after builds a fresh object: identity cannot hold across a resume.
    expect(beforeCall).toBeDefined()
    expect(afterCall).toBeDefined()
    expect(afterCall).not.toBe(beforeCall)
    expect(afterCall?.key).toBe(beforeCall?.key)
    expect(afterCall?.args).toEqual(beforeCall?.args)
  })

  test("a failing before stops the call: no start, no data, no cancel, no after", async () => {
    const events: Array<string> = []
    const job = Host.durableFn({
      start: () => Effect.sync(() => void events.push("start")).pipe(Effect.as("d")),
      wait: () => Effect.sync(() => void events.push("wait")),
      cancel: () => Effect.sync(() => void events.push("cancel")),
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: () => Effect.sync(() => void events.push("before")).pipe(Effect.andThen(Effect.fail(new Error("denied")))),
          after: () => Effect.sync(() => void events.push("after")),
        }),
      }),
    })
    expect(await run(runtime.execute("try { await job() } catch (e) { return e.message }"))).toMatchObject({
      ok: true,
      value: "denied",
    })
    expect(events).toEqual(["before"])
  })

  test("a failing start reports after(failure), and wait and cancel never run", async () => {
    const events: Array<string> = []
    const job = Host.durableFn({
      start: () => Effect.sync(() => void events.push("start")).pipe(Effect.andThen(Effect.fail(new Error("start nope")))),
      wait: () => Effect.sync(() => void events.push("wait")),
      cancel: () => Effect.sync(() => void events.push("cancel")),
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: () => Effect.sync(() => void events.push("before")),
          after: (_, ended) => Effect.sync(() => void events.push(`after ${ended.status} ${shown(ended)}`)),
        }),
      }),
    })
    expect(await run(runtime.execute("try { await job() } catch (e) { return e.message }"))).toMatchObject({
      ok: true,
      value: "start nope",
    })
    expect(events).toEqual(["before", "start", "after failure start nope"])
  })

  test("after sees a wait's success and failure", async () => {
    const events: Array<string> = []
    const done = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.succeed("fine"),
      cancel: () => Effect.void,
    })
    const bad = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.fail(new Error("wait nope")),
      cancel: () => Effect.void,
    })
    const hooks = {
      after: (_: Host.ObservedCall, ended: Host.CallResult) =>
        Effect.sync(() => void events.push(`after ${ended.status} ${shown(ended)}`)),
    }
    const runtime = Runtime.make({
      globals: () => ({ done: Host.observe(done, hooks), bad: Host.observe(bad, hooks) }),
    })
    expect(await run(runtime.execute("return await done()"))).toMatchObject({ ok: true, value: "fine" })
    expect(await run(runtime.execute("try { await bad() } catch (e) { return e.message }"))).toMatchObject({
      ok: true,
      value: "wait nope",
    })
    expect(events).toEqual(["after success fine", "after failure wait nope"])
  })

  test("a durable call's before and after get the same call object", async () => {
    let before: Host.ObservedCall | undefined
    let after: Host.ObservedCall | undefined
    let status: string | undefined
    const hooks: Host.ObserveHooks = {
      before: (call) => Effect.sync(() => void (before = call)),
      after: (call, ended) =>
        Effect.sync(() => {
          after = call
          status = ended.status
        }),
    }
    const done = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.succeed("fine"),
      cancel: () => Effect.void,
    })
    const bad = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.fail(new Error("wait nope")),
      cancel: () => Effect.void,
    })
    const runtime = Runtime.make({
      globals: () => ({ done: Host.observe(done, hooks), bad: Host.observe(bad, hooks) }),
    })
    expect(await run(runtime.execute("return await done()"))).toMatchObject({ ok: true, value: "fine" })
    expect(status).toBe("success")
    expect(after).toBe(before)
    before = after = undefined
    expect(await run(runtime.execute("try { await bad() } catch (e) { return e.message }"))).toMatchObject({
      ok: true,
      value: "wait nope",
    })
    expect(status).toBe("failure")
    expect(after).toBe(before)
  })

  test("a durable call aborted in wait gives after the start's call object", async () => {
    let before: Host.ObservedCall | undefined
    let after: Host.ObservedCall | undefined
    let status: string | undefined
    const waiting = Promise.withResolvers<void>()
    const job = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.andThen(Effect.sync(() => waiting.resolve()), Effect.never),
      cancel: () => Effect.void,
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: (call) => Effect.sync(() => void (before = call)),
          after: (call, ended) =>
            Effect.sync(() => {
              after = call
              status = ended.status
            }),
        }),
      }),
    })
    await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(runtime.execute("return await job()"))
        yield* Effect.promise(() => waiting.promise)
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(status).toBe("interrupted")
    expect(after).toBe(before)
  })

  test("a suspend that stops a pending start fires no after and no cancel", async () => {
    const events: Array<string> = []
    const started = Promise.withResolvers<void>()
    const gate = Promise.withResolvers<string>()
    const job = Host.durableFn({
      start: () => Effect.promise(() => gate.promise),
      wait: () => Effect.succeed("done"),
      cancel: () => Effect.sync(() => void events.push("cancel")),
    })
    const observed = Host.observe(job, {
      before: () =>
        Effect.sync(() => {
          events.push("before")
          started.resolve()
        }),
      after: (_, ended) => Effect.sync(() => void events.push(`after ${ended.status}`)),
    })
    let suspending = false
    const call: Host.Call = {
      key: "test:0",
      suspending: () => suspending,
      signal: new AbortController().signal,
      context: undefined,
    }
    const work = observed.start([], call) as HostWork
    const stopper: { stop?: () => void } = {}
    const settled = new Promise<Settled>((resolve) => {
      stopper.stop = work.start(undefined, resolve) ?? undefined
    })
    await started.promise
    // A suspend detaches a start still pending: the driver stops it while suspending() is true.
    suspending = true
    stopper.stop?.()
    const final = await settled
    expect(final.ok).toBe(false)
    if (!final.ok) expect(final.error).toBeInstanceOf(Interrupted)
    expect(events).toEqual(["before"])
  })

  test("a durable call without after records nothing as reported", async () => {
    let reported = false
    let records = 0
    const call: Host.DurableCall = {
      key: "test:0",
      args: [],
      suspending: () => false,
      signal: new AbortController().signal,
      context: undefined,
      reported: {
        get: () => reported,
        set: () => {
          reported = true
          records++
        },
      },
    }
    const job = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.succeed(1),
      cancel: () => Effect.void,
    })
    const observed = Host.observe(job, { before: () => Effect.void })
    for (const work of [
      observed.start([], call) as HostWork,
      observed.wait("d", call) as HostWork,
      observed.cancel("d", call) as HostWork,
    ]) {
      await new Promise<void>((resolve) => void work.start(undefined, () => resolve()))
    }
    expect(records).toBe(0)
  })

  test("an interruption while before is pending runs no start, after or cancel", async () => {
    const events: Array<string> = []
    const started = Promise.withResolvers<void>()
    const job = Host.durableFn({
      start: () =>
        Effect.sync(() => {
          events.push("start")
          return "d"
        }),
      wait: () =>
        Effect.sync(() => {
          events.push("wait")
          return "done"
        }),
      cancel: () => Effect.sync(() => void events.push("cancel")),
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: () =>
            Effect.andThen(
              Effect.sync(() => {
                events.push("before")
                started.resolve()
              }),
              Effect.never,
            ),
          after: (_, ended) => Effect.sync(() => void events.push(`after ${ended.status}`)),
        }),
      }),
    })
    await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(runtime.execute("return await job()"))
        yield* Effect.promise(() => started.promise)
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(events).toEqual(["before"])
  })

  test("a real abort during wait reports interrupted once, and cancel does not report again", async () => {
    const events: Array<string> = []
    const waiting = Promise.withResolvers<void>()
    const job = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () =>
        Effect.andThen(
          Effect.sync(() => {
            events.push("wait")
            waiting.resolve()
          }),
          Effect.never,
        ),
      cancel: () => Effect.sync(() => void events.push("cancel")),
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: () => Effect.sync(() => void events.push("before")),
          after: (_, ended) => Effect.sync(() => void events.push(`after ${ended.status}`)),
        }),
      }),
    })
    await run(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(runtime.execute("return await job()"))
        yield* Effect.promise(() => waiting.promise)
        yield* Fiber.interrupt(fiber)
      }),
    )
    expect(events).toEqual(["before", "wait", "after interrupted", "cancel"])
    expect(events.filter((event) => event === "after interrupted")).toHaveLength(1)
  })

  test("a suspend during wait fires no after and no cancel", async () => {
    const events: Array<string> = []
    const waiting = Promise.withResolvers<void>()
    const job = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () =>
        Effect.andThen(
          Effect.sync(() => {
            events.push("wait")
            waiting.resolve()
          }),
          Effect.never,
        ),
      cancel: () => Effect.sync(() => void events.push("cancel")),
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: () => Effect.sync(() => void events.push("before")),
          after: (_, ended) => Effect.sync(() => void events.push(`after ${ended.status}`)),
        }),
      }),
    })
    const program = runtime.program("return await job()", { runId: "r" })
    const fiber = Effect.runFork(program.run())
    await waiting.promise
    const suspended = await run(program.suspend())
    expect(await run(Fiber.join(fiber))).toBe(suspended)
    expect(events).toEqual(["before", "wait"])
  })

  test("a hand-built DurableFn's phases are settled through HostWork, like the Fn fallback", async () => {
    const events: Array<string> = []
    const settled = (value: unknown) => new HostWork((_, done) => done({ ok: true, value }))
    const job = new Host.DurableFn(
      ([n]: ReadonlyArray<unknown>) => settled({ id: Number(n) }),
      (data: unknown) => settled(`job ${(data as { id: number }).id}`),
      () => settled(undefined),
    )
    const bad = new Host.DurableFn(
      () => settled("d"),
      () => new HostWork((_, done) => done({ ok: false, error: new Error("hand nope") })),
      () => settled(undefined),
    )
    const hooks = {
      before: () => Effect.sync(() => void events.push("before")),
      after: (_: Host.ObservedCall, ended: Host.CallResult) => Effect.sync(() => void events.push(`after ${ended.status} ${shown(ended)}`)),
    }
    const runtime = Runtime.make({ globals: () => ({ job: Host.observe(job, hooks), bad: Host.observe(bad, hooks) }) })
    expect(await run(runtime.execute("return await job(3)"))).toMatchObject({ ok: true, value: "job 3" })
    expect(await run(runtime.execute("try { await bad() } catch (e) { return e.message }"))).toMatchObject({
      ok: true,
      value: "hand nope",
    })
    expect(events).toEqual(["before", "after success job 3", "before", "after failure hand nope"])
  })

  test("the driver drops each finished durable call's observed state while the run goes on", async () => {
    const refs: Array<WeakRef<Host.ObservedCall>> = []
    const parked = Promise.withResolvers<void>()
    const release = Promise.withResolvers<number>()
    const job = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.succeed(1),
      cancel: () => Effect.void,
    })
    const runtime = Runtime.make({
      globals: () => ({
        job: Host.observe(job, {
          before: (call) => Effect.sync(() => void refs.push(new WeakRef(call))),
          after: () => Effect.void,
        }),
        plain: job,
        gate: Host.fn(() => {
          parked.resolve()
          return Effect.promise(() => release.promise)
        }),
      }),
    })
    const execution = run(
      runtime.execute(
        [
          "let total = 0",
          "for (let i = 0; i < 20; i++) total += await job()",
          "for (let i = 0; i < 20; i++) total += await plain()",
          "return total + (await gate())",
        ].join("\n"),
    ),
    )
    await parked.promise
    expect(refs).toHaveLength(20)
    // The run is still alive, waiting on gate: only the driver could still hold the finished calls.
    await collect(() => refs.every((ref) => ref.deref() === undefined))
    expect(refs.filter((ref) => ref.deref() !== undefined)).toHaveLength(0)
    release.resolve(2)
    expect(await execution).toMatchObject({ ok: true, value: 42 })
  })

  test("a finished run is not retained after execute returns", async () => {
    let ref: WeakRef<object> | undefined
    await (async () => {
      const marker = { buf: new Uint8Array(1024 * 1024) }
      ref = new WeakRef(marker)
      const runtime = Runtime.make({
        globals: () => ({ ping: Host.fn(() => marker.buf.byteLength) }),
      })
      expect(await run(runtime.execute("return ping()"))).toMatchObject({ ok: true, value: 1024 * 1024 })
    })()
    await collect(() => ref?.deref() === undefined)
    expect(ref?.deref()).toBeUndefined()
  })
  test("durable hooks and phases run with the run's services", async () => {
    class Counter extends Context.Service<Counter, { readonly next: () => number }>()("Counter") {}
    const counter = () => {
      let n = 0
      return { next: () => ++n }
    }
    const events: Array<string> = []
    const job = Host.durableFn({
      start: () =>
        Effect.map(Counter, (c) => {
          events.push(`start${c.next()}`)
          return "d"
        }),
      wait: () =>
        Effect.map(Counter, (c) => {
          events.push(`wait${c.next()}`)
          return "done"
        }),
      cancel: () => Effect.void,
    })
    const observed = Host.observe(job, {
      before: () => Effect.map(Counter, (c) => void events.push(`before${c.next()}`)),
      after: () => Effect.map(Counter, (c) => void events.push(`after${c.next()}`)),
    })
    const runtime = Runtime.make({ globals: () => ({ job: observed }) })
    const effect = runtime.execute("return await job()")
    // @ts-expect-error Counter is the hooks' service, so the runtime needs it
    void (() => Effect.runPromise(effect))
    expect(await run(Effect.provideService(effect, Counter, counter()))).toMatchObject({ ok: true, value: "done" })
    expect(events).toEqual(["before1", "start2", "wait3", "after4"])
  })

  test("observing a durable function does not change the snapshot's host identity", async () => {
    const hold = Host.durableFn({
      start: () => Effect.succeed("d"),
      wait: () => Effect.never,
      cancel: () => Effect.void,
      properties: { start: Host.fn(() => 1) },
    })
    const suspendWith = async (fn: Host.DurableFn) => {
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
})

describe("Host.observe for namespaces, properties and plain functions", () => {
  test("namespace calls carry their resolved path, keys stay, and a HostFailure passes through", async () => {
    const events: Array<string> = []
    const ns = Host.namespace({
      keys: () => ["read", "nested"],
      resolve: (path) => {
        const name = path.join(".")
        if (name === "read") return Host.fn(() => "read")
        if (name === "nested.work") return Host.fn(() => "worked")
        return Host.missing(`no ${name}`)
      },
    })
    const hooks = {
      before: (call: Host.ObservedCall) => Effect.sync(() => void events.push(`before ${call.path.join(".")}`)),
      after: (call: Host.ObservedCall, ended: Host.CallResult) =>
        Effect.sync(() => void events.push(`after ${call.path.join(".")} ${ended.status}`)),
    }
    const runtime = Runtime.make({ globals: () => ({ ns: Host.observe(ns, hooks) }) })
    expect(await run(runtime.execute("return [Object.keys(ns), ns.read(), ns.nested.work()]"))).toMatchObject({
      ok: true,
      value: [["read", "nested"], "read", "worked"],
    })
    expect(events).toEqual(["before read", "after read success", "before nested.work", "after nested.work success"])
    expect(await run(runtime.execute("try { ns.nope() } catch (e) { return e.message }"))).toMatchObject({
      ok: true,
      value: "no nope",
    })
    expect(events).toHaveLength(4)
  })

  test("function members of properties are observed, with their keys appended to the path", async () => {
    const events: Array<string> = []
    const agent = Host.fn(([task]: ReadonlyArray<unknown>) => `ran ${task}`, {
      properties: {
        start: Host.fn(() => "started"),
        nested: { work: Host.fn(() => "worked"), version: 2 },
        job: Host.durableFn({ start: () => Effect.succeed("d"), wait: () => Effect.succeed("done"), cancel: () => Effect.void }),
        version: "1",
      },
    })
    const hooks = {
      before: (call: Host.ObservedCall) => Effect.sync(() => void events.push(`before ${call.path.join(".")}`)),
      after: (call: Host.ObservedCall, ended: Host.CallResult) =>
        Effect.sync(() => void events.push(`after ${call.path.join(".")} ${ended.status}`)),
    }
    const runtime = Runtime.make({ globals: () => ({ agent: Host.observe(agent, hooks) }) })
    expect(
      await run(
        runtime.execute(`return [agent("t"), agent.start(), agent.nested.work(), await agent.job(), agent.version, agent.nested.version, Object.keys(agent), Object.keys(agent.nested)]`),
      ),
    ).toMatchObject({
      ok: true,
      value: ["ran t", "started", "worked", "done", "1", 2, ["start", "nested", "job", "version"], ["work", "version"]],
    })
    expect(events).toEqual([
      "before ",
      "after  success",
      "before start",
      "after start success",
      "before nested.work",
      "after nested.work success",
      "before job",
      "after job success",
    ])
  })

  test("a plain function is lowered as a plain global is, keeping its name, length, type and members", async () => {
    const events: Array<string> = []
    function greet(name: string, greeting: string) {
      return `${greeting} ${name}`
    }
    const plain = Object.assign(greet, { twice: (n: number) => n * 2 })
    const observed = Host.observe(plain as unknown as (...args: Array<unknown>) => unknown, {
      before: (call: Host.ObservedCall) => Effect.sync(() => void events.push(`before ${call.path.join(".")}`)),
    })
    expect(observed.type).toBe("sync")
    expect(observed.takesFunctions).toBe(true)
    expect(observed.source).toBe(plain)
    const runtime = Runtime.make({ globals: () => ({ greet: observed }) })
    expect(await run(runtime.execute("return [greet.name, greet.length, greet('x', 'hi'), greet.twice(4)]"))).toMatchObject({
      ok: true,
      value: ["greet", 2, "hi x", 8],
    })
    expect(events).toEqual(["before ", "before twice"])
  })
})
