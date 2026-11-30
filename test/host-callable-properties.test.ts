import { describe, expect, test } from "bun:test"
import { Context, Effect, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/effect/index.js"
import { Host as PromiseHost, Runtime as PromiseRuntime } from "../src/index.js"

class ServiceA extends Context.Service<ServiceA, { readonly run: (prompt: string) => string }>()("ServiceA") {}
class ServiceB extends Context.Service<ServiceB, { readonly start: (name: string) => string }>()("ServiceB") {}
class ServiceC extends Context.Service<ServiceC, { readonly stop: (id: string) => string }>()("ServiceC") {}

const latch = <A = void>() => {
  let resolve!: (value: A) => void
  const promise = new Promise<A>((done) => (resolve = done))
  return { promise, resolve }
}

describe("callable host functions with properties", () => {
  test("Host.fn properties expose methods, nested objects, namespaces, and constants on one callable global", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        agent: PromiseHost.fn(
          async ([prompt]) => `ran:${String(prompt)}`,
          {
            type: "async",
            properties: {
              version: 2,
              defaults: { effort: "high" },
              start: PromiseHost.fn(async ([opts]) => `started:${(opts as { name: string }).name}`, { type: "async" }),
              tools: PromiseHost.namespace({
                keys: () => ["ping"],
                resolve: (path) =>
                  path.join(".") === "ping" ? PromiseHost.fn(() => "pong") : PromiseHost.missing(`no ${path.join(".")}`),
              }),
            },
          },
        ),
      }),
    })

    const result = await runtime.execute(`
      const { start, version } = agent
      return {
        type: typeof agent,
        isFn: agent instanceof Function,
        keys: Object.keys(agent),
        direct: await agent("hello"),
        started: await agent.start({ name: "worker" }),
        destructured: await start({ name: "two" }),
        version,
        effort: agent.defaults.effort,
        tool: agent.tools.ping(),
        toolKeys: Object.keys(agent.tools),
      }
    `)
    expect(result).toMatchObject({
      ok: true,
      value: {
        type: "function",
        isFn: true,
        keys: ["version", "defaults", "start", "tools"],
        direct: "ran:hello",
        started: "started:worker",
        destructured: "started:two",
        version: 2,
        effort: "high",
        tool: "pong",
        toolKeys: ["ping"],
      },
    })
  })

  test("plain host functions with attached own properties work as globals and when returned dynamically", async () => {
    const makeWorker = (id: string) => {
      let closed = false
      const send = (msg: string) => (closed ? "closed" : `${id}:${msg}`)
      return Object.assign(send, {
        id,
        close: () => {
          closed = true
          return `bye:${id}`
        },
        meta: { kind: "worker", ping: () => `pong:${id}` },
      })
    }

    const globalFn = Object.assign((x: string) => `global:${x}`, {
      tag: "g1",
      helper: (y: string) => `help:${y}`,
    })

    const runtime = PromiseRuntime.make({
      globals: () => ({
        globalFn,
        spawn: PromiseHost.fn(([id]) => makeWorker(String(id))),
      }),
    })

    const result = await runtime.execute(`
      const w = spawn("w1")
      const first = w("hi")
      const ping = w.meta.ping()
      const bye = w.close()
      const after = w("again")
      return {
        global: [typeof globalFn, globalFn("a"), globalFn.tag, globalFn.helper("b"), Object.keys(globalFn)],
        worker: [typeof w, w.id, w.meta.kind, first, ping, bye, after, Object.keys(w)],
      }
    `)
    expect(result).toMatchObject({
      ok: true,
      value: {
        global: ["function", "global:a", "g1", "help:b", ["tag", "helper"]],
        worker: ["function", "w1", "worker", "w1:hi", "pong:w1", "bye:w1", "closed", ["id", "close", "meta"]],
      },
    })
  })

  test("dynamically returned Host.fn with properties and constructible Host.fn with static methods", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        makeHandle: PromiseHost.fn(([name]) =>
          PromiseHost.fn(([msg]) => `${String(name)}:${String(msg)}`, {
            properties: {
              nameTag: String(name),
              stop: PromiseHost.fn(() => `stopped:${String(name)}`),
            },
          }),
        ),
        Box: PromiseHost.fn(([value]) => ({ value }), {
          constructible: true,
          properties: {
            from: PromiseHost.fn(([value]) => ({ value: Number(value) * 2 })),
          },
        }),
      }),
    })

    expect(
      await runtime.execute(`
        const h = makeHandle("alpha")
        return [h("go"), h.nameTag, h.stop(), new Box(3).value, Box.from(4).value]
      `),
    ).toMatchObject({
      ok: true,
      value: ["alpha:go", "alpha", "stopped:alpha", 3, 8],
    })
  })

  test("Host.durableFn properties do not collide with durable start/wait/cancel hooks", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        agent: PromiseHost.durableFn<{ prompt: string }>({
          start: ([prompt]) => ({ prompt: String(prompt) }),
          wait: (data) => `done:${data.prompt}`,
          cancel: () => {},
          properties: {
            start: PromiseHost.fn(([name]) => `handle:${String(name)}`),
            wait: PromiseHost.fn(() => "prop-wait"),
            cancel: PromiseHost.fn(() => "prop-cancel"),
          },
        }),
      }),
    })

    expect(
      await runtime.execute(`return [await agent("task"), agent.start("w1"), agent.wait(), agent.cancel()]`),
    ).toMatchObject({
      ok: true,
      value: ["done:task", "handle:w1", "prop-wait", "prop-cancel"],
    })
  })

  test("takesFunctions accepts dynamically returned callable handles and their methods, but not globals", async () => {
    const close = () => "closed"
    const worker = Object.assign((msg: string) => msg, { close })
    const globalStart = () => "started"

    const runtime = PromiseRuntime.make({
      globals: () => ({
        agent: PromiseHost.fn(() => "ok", { properties: { start: globalStart } }),
        spawn: PromiseHost.fn(() => worker),
        check: PromiseHost.fn(
          ([a, b]) => a === worker && b === close,
          { takesFunctions: true },
        ),
      }),
    })

    expect(await runtime.execute(`const w = spawn(); return check(w, w.close)`)).toMatchObject({ ok: true, value: true })
    expect(await runtime.execute(`check(agent, agent.start)`)).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("contains a function, which cannot be passed to the host") },
    })
  })

  test("circular references on function properties throw a TypeError", async () => {
    const cyclicPlain = Object.assign(() => 1, {} as Record<string, unknown>)
    cyclicPlain.self = cyclicPlain

    const cyclicProps: Record<string, unknown> = {}
    const cyclicHostFn = PromiseHost.fn(() => 1, { properties: cyclicProps })
    cyclicProps.self = cyclicHostFn

    const runtime = PromiseRuntime.make({
      globals: () => ({
        plain: PromiseHost.fn(() => cyclicPlain),
        hostFn: PromiseHost.fn(() => cyclicHostFn),
      }),
    })

    for (const call of ["plain()", "hostFn()"]) {
      expect(await runtime.execute(call)).toMatchObject({
        ok: false,
        error: { message: expect.stringContaining("circular value") },
      })
    }
  })

  test("Effect Services<G> infers services from callable functions and all nested properties", async () => {
    const runtime = Runtime.make({
      globals: () => ({
        agent: Host.fn(([prompt]) => Effect.map(ServiceA, (a) => a.run(String(prompt))), {
          type: "async",
          properties: {
            start: Host.fn(([name]) => Effect.map(ServiceB, (b) => b.start(String(name))), { type: "async" }),
            nested: {
              stop: Host.durableFn({
                start: ([id]) => Effect.succeed(String(id)),
                wait: (id) => Effect.map(ServiceC, (c) => c.stop(id)),
                cancel: () => Effect.void,
              }),
            },
          },
        }),
        plainWithProps: Object.assign(
          (prompt: string) => Effect.map(ServiceA, (a) => a.run(prompt)),
          {
            start: Host.fn(([name]) => Effect.map(ServiceB, (b) => b.start(String(name)))),
          },
        ),
      }),
    })

    const effect = runtime.execute(`
      return [
        await agent("p1"),
        await agent.start("w1"),
        await agent.nested.stop("s1"),
        plainWithProps("p2"),
        plainWithProps.start("w2"),
      ]
    `)

    // @ts-expect-error ServiceA, ServiceB, and ServiceC are required
    void (() => Effect.runPromise(effect))
    // @ts-expect-error ServiceB and ServiceC are still missing
    void (() => Effect.runPromise(Effect.provideService(effect, ServiceA, { run: (p) => p })))
    void (() =>
      Effect.runPromise(
        // @ts-expect-error ServiceC is still missing
        effect.pipe(
          Effect.provideService(ServiceA, { run: (p) => p }),
          Effect.provideService(ServiceB, { start: (n) => n }),
        ),
      ))

    const result = await Effect.runPromise(
      effect.pipe(
        Effect.provideService(ServiceA, { run: (p) => `A:${p}` }),
        Effect.provideService(ServiceB, { start: (n) => `B:${n}` }),
        Effect.provideService(ServiceC, { stop: (id) => `C:${id}` }),
      ),
    )
    expect(result).toMatchObject({
      ok: true,
      value: ["A:p1", "B:w1", "C:s1", "A:p2", "B:w2"],
    })
  })

  test("global callable functions and their attached methods survive suspend and resume (including mid-call)", async () => {
    const started = latch()
    const gate = latch<string>()
    const keys: Array<string> = []

    const make = (hangStart: boolean) =>
      Runtime.make({
        globals: () => ({
          agent: Host.fn(
            ([prompt]) => Effect.succeed(`ran:${String(prompt)}`),
            {
              type: "async",
              idempotent: true,
              properties: {
                start: Host.fn(
                  ([name], call) => {
                    keys.push(call.key)
                    if (hangStart) {
                      return Effect.andThen(
                        Effect.sync(() => started.resolve()),
                        Effect.promise(() => gate.promise),
                      )
                    }
                    return Effect.succeed(`started:${String(name)}`)
                  },
                  { type: "async", idempotent: true },
                ),
                tools: Host.namespace({
                  keys: () => ["ping"],
                  resolve: () => Host.fn(() => Effect.succeed("pong"), { type: "async", idempotent: true }),
                }),
              },
            },
          ),
          plain: Object.assign((x: string) => `p:${x}`, {
            idempotentMethod: Host.fn(([n]) => Effect.succeed(`m:${String(n)}`), { type: "async", idempotent: true }),
          }),
        }),
      })

    const code = `
      const direct = agent
      const start = agent.start
      agent.tag = "mutated"
      const started = await start("w1")
      return [await direct("p1"), started, agent.tag, await agent.tools.ping(), plain("x"), await plain.idempotentMethod("y")]
    `
    const program = make(true).program(code, { runId: "c" })
    const fiber = Effect.runFork(program.run())
    await started.promise
    const suspended = await Effect.runPromise(program.suspend())
    expect(await Effect.runPromise(Fiber.join(fiber))).toBe(suspended)
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const resumed = await Effect.runPromise(make(false).resume(toBytes(suspended.state)).run())
    expect(resumed).toMatchObject({
      ok: true,
      value: ["ran:p1", "started:w1", "mutated", "pong", "p:x", "m:y"],
    })
    expect(keys).toEqual(["c:0", "c:0"])
  })

  test("callable handle returned from a host function with snapshot hooks survives suspend and resume", async () => {
    const waiting = latch()
    const gate = latch<void>()

    const makeWorker = (id: string) =>
      Object.assign((msg: string) => `${id}:${msg}`, {
        id,
        close: () => `closed:${id}`,
      })

    const make = (hangWait: boolean) =>
      Runtime.make({
        globals: () => ({
          spawn: Host.fn(([id]) => makeWorker(String(id)), {
            snapshot: {
              encode: (value) => ({ id: (value as { id: string }).id }),
              decode: (data) => makeWorker((data as { id: string }).id),
            },
          }),
          pause: Host.fn(
            () =>
              hangWait
                ? Effect.andThen(
                    Effect.sync(() => waiting.resolve()),
                    Effect.promise(() => gate.promise),
                  )
                : Effect.void,
            { type: "async", idempotent: true },
          ),
        }),
      })

    const code = `
      const w = spawn("w7")
      const before = w("one")
      await pause()
      return [before, w("two"), w.close(), w.id]
    `
    const program = make(true).program(code)
    const fiber = Effect.runFork(program.run())
    await waiting.promise
    const suspended = await Effect.runPromise(program.suspend())
    expect(await Effect.runPromise(Fiber.join(fiber))).toBe(suspended)
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const resumed = await Effect.runPromise(make(false).resume(toBytes(suspended.state)).run())
    expect(resumed).toMatchObject({
      ok: true,
      value: ["w7:one", "w7:two", "closed:w7", "w7"],
    })
  })

  test("Host.fn handle with properties returned from a snapshot-hooked function survives suspend and resume", async () => {
    const waiting = latch()
    const gate = latch<void>()

    const makeHandle = (id: string) =>
      Host.fn(([msg]) => `${id}:${String(msg)}`, {
        properties: {
          id,
          close: Host.fn(() => `closed:${id}`),
        },
      })

    const make = (hangWait: boolean) =>
      Runtime.make({
        globals: () => ({
          spawn: Host.fn(([id]) => makeHandle(String(id)), {
            snapshot: {
              encode: (value) => ({ id: (value as { properties: { id: string } }).properties.id }),
              decode: (data) => makeHandle((data as { id: string }).id),
            },
          }),
          pause: Host.fn(
            () =>
              hangWait
                ? Effect.andThen(
                    Effect.sync(() => waiting.resolve()),
                    Effect.promise(() => gate.promise),
                  )
                : Effect.void,
            { type: "async", idempotent: true },
          ),
        }),
      })

    const program = make(true).program(`
      const h = spawn("h3")
      const before = h("a")
      await pause()
      return [before, h("b"), h.close(), h.id]
    `)
    const fiber = Effect.runFork(program.run())
    await waiting.promise
    const suspended = await Effect.runPromise(program.suspend())
    expect(await Effect.runPromise(Fiber.join(fiber))).toBe(suspended)
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const resumed = await Effect.runPromise(make(false).resume(toBytes(suspended.state)).run())
    expect(resumed).toMatchObject({
      ok: true,
      value: ["h3:a", "h3:b", "closed:h3", "h3"],
    })
  })

  test("module imports expose a callable global as default and its properties as named exports", async () => {
    const runtime = PromiseRuntime.make({
      modules: { agent: "agent" },
      globals: () => ({
        agent: PromiseHost.fn(([prompt]) => `ran:${String(prompt)}`, {
          properties: {
            start: PromiseHost.fn(([name]) => `started:${String(name)}`),
            version: 1,
          },
        }),
      }),
    })

    expect(
      await runtime.execute(`
        import agent, { start, version } from "agent"
        import * as mod from "agent"
        return [agent("p"), start("w"), version, mod.default("q"), mod.start("z")]
      `),
    ).toMatchObject({
      ok: true,
      value: ["ran:p", "started:w", 1, "ran:q", "started:z"],
    })
  })

  test("resuming into a runtime missing a property on a global callable function fails with SnapshotError", async () => {
    const waiting = latch()
    const first = PromiseRuntime.make({
      globals: () => ({
        agent: PromiseHost.fn(() => "ok", {
          properties: { start: PromiseHost.fn(() => "started") },
        }),
        pause: PromiseHost.fn(
          () => {
            waiting.resolve()
            return new Promise(() => {})
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const second = PromiseRuntime.make({
      globals: () => ({
        agent: PromiseHost.fn(() => "ok"),
        pause: PromiseHost.fn(() => "done", { type: "async", idempotent: true }),
      }),
    })

    const program = first.program(`await pause(); return agent()`)
    const running = program.run()
    await waiting.promise
    const suspended = await program.suspend()
    expect(await running).toBe(suspended)
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    await expect(second.resume(toBytes(suspended.state)).run()).rejects.toMatchObject({ name: "SnapshotError" })
  })
})
