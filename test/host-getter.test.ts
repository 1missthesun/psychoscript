import { describe, expect, test } from "bun:test"
import { Context, Effect, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/effect/index.js"
import { Host as PromiseHost, Runtime as PromiseRuntime } from "../src/index.js"

class EnvService extends Context.Service<EnvService, { readonly read: () => Record<string, string> }>()(
  "EnvService",
) {}

const latch = <A = void>() => {
  let resolve!: (value: A) => void
  const promise = new Promise<A>((done) => (resolve = done))
  return { promise, resolve }
}

describe("Host.getter", () => {
  test("is lazy: not invoked during Runtime.make or Object.keys, only when read", async () => {
    let calls = 0
    const runtime = PromiseRuntime.make({
      globals: () => ({
        box: {
          value: PromiseHost.getter(() => {
            calls++
            return 42
          }),
          other: 1,
        },
      }),
    })

    expect(calls).toBe(0)

    const untouched = await runtime.execute(`return { keys: Object.keys(box), other: box.other }`)
    expect(untouched).toMatchObject({ ok: true, value: { keys: ["value", "other"], other: 1 } })
    expect(calls).toBe(0)

    const read = await runtime.execute(`return box.value + box.value`)
    expect(read).toMatchObject({ ok: true, value: 84 })
    expect(calls).toBe(2)
  })

  test("supports sync return value and async Promise suspension via GETTER_BLOCKED", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        syncObj: {
          num: PromiseHost.getter(() => 21),
        },
        asyncObj: {
          num: PromiseHost.getter(async () => {
            await new Promise((r) => setTimeout(r, 5))
            return 21
          }),
        },
      }),
    })

    const result = await runtime.execute(`
      const a = syncObj.num
      const b = asyncObj.num
      return { a, b, sum: a + b }
    `)
    expect(result).toMatchObject({ ok: true, value: { a: 21, b: 21, sum: 42 } })
  })

  test("Effect API supports sync, Promise, Effect.sleep suspension, and service requirements", async () => {
    const runtime = Runtime.make({
      globals: () => ({
        cfg: {
          sync: Host.getter(() => "ok"),
          fromPromise: Host.getter(async () => {
            await new Promise((r) => setTimeout(r, 5))
            return "promised"
          }),
          fromEffect: Host.getter(() =>
            Effect.gen(function* () {
              yield* Effect.sleep("5 millis")
              const env = yield* EnvService
              return env.read()
            }),
          ),
        },
      }),
    })

    const result = await Effect.runPromise(
      runtime
        .execute(`
          const { FOO } = cfg.fromEffect
          return {
            sync: cfg.sync,
            fromPromise: cfg.fromPromise,
            foo: FOO,
            hasBar: "BAR" in cfg.fromEffect,
          }
        `)
        .pipe(Effect.provideService(EnvService, { read: () => ({ FOO: "bar", BAR: "baz" }) })),
    )

    expect(result).toMatchObject({
      ok: true,
      value: {
        sync: "ok",
        fromPromise: "promised",
        foo: "bar",
        hasBar: true,
      },
    })
  })

  test("process.env-style object operations work for both sync and async getters", async () => {
    const makeGlobals = (asyncMode: boolean) => ({
      proc: {
        env: PromiseHost.getter(() => {
          const data = { FOO: "bar", EMPTY: "" }
          return asyncMode ? new Promise((r) => setTimeout(() => r(data), 5)) : data
        }),
      },
    })

    for (const asyncMode of [false, true]) {
      const runtime = PromiseRuntime.make({ globals: () => makeGlobals(asyncMode) })
      const result = await runtime.execute(`
        const { FOO, MISSING } = proc.env
        return {
          direct: proc.env.FOO,
          missing: proc.env.NOPE === undefined,
          destructured: FOO,
          destructuredMissing: MISSING === undefined,
          hasFoo: "FOO" in proc.env,
          hasNope: "NOPE" in proc.env,
          keys: Object.keys(proc.env),
          empty: proc.env.EMPTY,
        }
      `)
      expect(result).toMatchObject({
        ok: true,
        value: {
          direct: "bar",
          missing: true,
          destructured: "bar",
          destructuredMissing: true,
          hasFoo: true,
          hasNope: false,
          keys: ["FOO", "EMPTY"],
          empty: "",
        },
      })
    }
  })

  test("propagates sync throws, rejected Promises, and Effect failures", async () => {
    const promiseRuntime = PromiseRuntime.make({
      globals: () => ({
        bad: {
          syncThrow: PromiseHost.getter(() => {
            throw PromiseHost.fail("Denied", "no access")
          }),
          asyncReject: PromiseHost.getter(async () => {
            await new Promise((r) => setTimeout(r, 5))
            throw new Error("boom async")
          }),
        },
      }),
    })

    const caught = await promiseRuntime.execute(`
      let syncErr, asyncErr
      try { bad.syncThrow } catch (e) { syncErr = e.message }
      try { bad.asyncReject } catch (e) { asyncErr = e.message }
      return { syncErr, asyncErr }
    `)
    expect(caught).toMatchObject({
      ok: true,
      value: { syncErr: "no access", asyncErr: "boom async" },
    })

    const uncaught = await promiseRuntime.execute(`return bad.syncThrow`)
    expect(uncaught.ok).toBe(false)
    if (!uncaught.ok) {
      expect(uncaught.error.kind).toBe("Denied")
      expect(uncaught.error.message).toContain("no access")
    }

    const effectRuntime = Runtime.make({
      globals: () => ({
        bad: {
          effectFail: Host.getter(() =>
            Effect.gen(function* () {
              yield* Effect.sleep("5 millis")
              return yield* Effect.fail(Host.fail("EnvDenied", "env blocked"))
            }),
          ),
        },
      }),
    })

    const effectUncaught = await Effect.runPromise(effectRuntime.execute(`return bad.effectFail`))
    expect(effectUncaught.ok).toBe(false)
    if (!effectUncaught.ok) {
      expect(effectUncaught.error.kind).toBe("EnvDenied")
      expect(effectUncaught.error.message).toContain("env blocked")
    }
  })

  test("preserves host isolation and descriptor invariants", async () => {
    const hostEnv: Record<string, string> = { SECRET: "original" }
    const runtime = PromiseRuntime.make({
      globals: () => ({
        proc: {
          env: PromiseHost.getter(() => ({ ...hostEnv })),
          hidden: PromiseHost.getter(() => "shh", { enumerable: false }),
        },
      }),
    })

    const result = await runtime.execute(`
      const env = proc.env
      env.SECRET = "hacked"
      env.EXTRA = "injected"

      let assignThrew = false
      try {
        proc.env = { SECRET: "overwritten" }
      } catch (e) {
        assignThrew = e instanceof TypeError
      }

      const desc = Object.getOwnPropertyDescriptor(proc, "env")
      const hiddenDesc = Object.getOwnPropertyDescriptor(proc, "hidden")

      return {
        freshRead: proc.env.SECRET,
        freshHasExtra: "EXTRA" in proc.env,
        assignThrew,
        hasGet: typeof desc.get === "function",
        hasSet: desc.set === undefined,
        getterName: desc.get.name,
        getterLength: desc.get.length,
        enumerable: desc.enumerable,
        hiddenEnumerable: hiddenDesc.enumerable,
        hiddenValue: proc.hidden,
        keys: Object.keys(proc),
      }
    `)

    expect(hostEnv).toEqual({ SECRET: "original" })
    expect(result).toMatchObject({
      ok: true,
      value: {
        freshRead: "original",
        freshHasExtra: false,
        assignThrew: true,
        hasGet: true,
        hasSet: true,
        getterName: "get env",
        getterLength: 0,
        enumerable: true,
        hiddenEnumerable: false,
        hiddenValue: "shh",
        keys: ["env"],
      },
    })
  })

  test("works on Host.fn properties and dynamically returned plain objects", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        tool: PromiseHost.fn(() => ({ live: PromiseHost.getter(() => "dynamic") }), {
          properties: {
            status: PromiseHost.getter(() => "ready"),
          },
        }),
      }),
    })

    const result = await runtime.execute(`
      const handle = tool()
      return { status: tool.status, live: handle.live }
    `)
    expect(result).toMatchObject({ ok: true, value: { status: "ready", live: "dynamic" } })
  })

  test("rejects bare Host.getter outside an object property", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        makeBad: PromiseHost.fn(() => [PromiseHost.getter(() => 1)]),
      }),
    })
    const result = await runtime.execute(`return makeBad()`)
    expect(result.ok).toBe(false)
    if (!result.ok) expect(result.error.message).toContain("host getter")
  })

  test("Host.observe observes Host.getter directly and inside properties (Promise and Effect APIs)", async () => {
    const promiseEvents: Array<string> = []
    const promiseRuntime = PromiseRuntime.make({
      globals: () => ({
        box: {
          direct: PromiseHost.observe(
            PromiseHost.getter(async () => {
              await new Promise((r) => setTimeout(r, 5))
              return "val"
            }),
            {
              before: (call) => {
                promiseEvents.push(`before:${call.path.join(".")}`)
              },
              after: (call, res) => {
                promiseEvents.push(`after:${call.path.join(".")}:${res.status}:${res.status === "success" ? res.value : ""}`)
              },
            },
          ),
        },
        agent: PromiseHost.observe(
          PromiseHost.fn(() => "ok", {
            properties: {
              env: PromiseHost.getter(() => ({ A: "1" })),
            },
          }),
          {
            before: (call) => {
              promiseEvents.push(`agent:before:${call.path.join(".")}`)
            },
            after: (call, res) => {
              promiseEvents.push(`agent:after:${call.path.join(".")}:${res.status}`)
            },
          },
        ),
      }),
    })

    const pRes = await promiseRuntime.execute(`return { direct: box.direct, a: agent.env.A }`)
    expect(pRes).toMatchObject({ ok: true, value: { direct: "val", a: "1" } })
    expect(promiseEvents).toEqual([
      "before:",
      "after::success:val",
      "agent:before:env",
      "agent:after:env:success",
    ])

    const effectEvents: Array<string> = []
    const effectRuntime = Runtime.make({
      globals: () => ({
        box: {
          direct: Host.observe(
            Host.getter(() =>
              Effect.gen(function* () {
                yield* Effect.sleep("5 millis")
                return "eff"
              }),
            ),
            {
              before: (call) =>
                Effect.sync(() => {
                  effectEvents.push(`before:${call.path.join(".")}`)
                }),
              after: (call, res) =>
                Effect.sync(() => {
                  effectEvents.push(`after:${call.path.join(".")}:${res.status}:${res.status === "success" ? res.value : ""}`)
                }),
            },
          ),
        },
      }),
    })

    const eRes = await Effect.runPromise(effectRuntime.execute(`return box.direct`))
    expect(eRes).toMatchObject({ ok: true, value: "eff" })
    expect(effectEvents).toEqual(["before:", "after::success:eff"])
  })

  test("aborts call.signal when a Promise-returning Host.getter is cancelled or times out", async () => {
    const started = latch()
    let seenSignal: AbortSignal | undefined
    const runtime = PromiseRuntime.make({
      globals: () => ({
        slow: {
          value: PromiseHost.getter((call) => {
            seenSignal = call.signal
            started.resolve()
            return new Promise(() => {})
          }),
        },
      }),
    })

    const controller = new AbortController()
    const run = runtime.execute(`return slow.value`, { signal: controller.signal })
    await started.promise
    expect(seenSignal?.aborted).toBe(false)
    controller.abort()
    await expect(run).rejects.toThrow("The run was aborted.")
    expect(seenSignal?.aborted).toBe(true)

    let timeoutSignal: AbortSignal | undefined
    const timed = PromiseRuntime.make({
      limits: { timeoutMs: 25 },
      globals: () => ({
        slow: {
          value: PromiseHost.getter((call) => {
            timeoutSignal = call.signal
            return new Promise(() => {})
          }),
        },
      }),
    })
    const timedRes = await timed.execute(`return slow.value`)
    expect(timedRes.ok).toBe(false)
    expect(timeoutSignal?.aborted).toBe(true)
  })

  test("survives program.suspend() and Runtime.resume() (unchanged, mutated object, and extracted getter)", async () => {
    let phase = "before"
    const started = latch()
    const release = latch<string>()

    const makeRuntime = () =>
      Runtime.make({
        globals: () => ({
          proc: {
            env: Host.getter(() => ({ PHASE: phase })),
          },
          pause: Host.fn(
            () =>
              Effect.promise(async () => {
                started.resolve()
                return await release.promise
              }),
            { type: "async", idempotent: true },
          ),
        }),
      })

    const rt1 = makeRuntime()
    const prog = rt1.program(`
      const first = proc.env.PHASE
      const extracted = Object.getOwnPropertyDescriptor(proc, "env").get
      proc.extra = 123
      const resumedVal = await pause()
      const second = proc.env.PHASE
      const fromExtracted = extracted().PHASE
      return { first, resumedVal, second, fromExtracted, extra: proc.extra }
    `)

    const fiber = Effect.runFork(prog.run())
    await started.promise
    const suspended = await Effect.runPromise(prog.suspend())
    await Effect.runPromise(Fiber.join(fiber))
    expect(suspended.ok).toBe("suspended")
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const bytes = toBytes(suspended.state)

    phase = "after"
    release.resolve("done")

    const rt2 = makeRuntime()
    const resumed = await Effect.runPromise(rt2.resume(bytes).run())
    expect(resumed).toMatchObject({
      ok: true,
      value: {
        first: "before",
        resumedVal: "done",
        second: "after",
        fromExtracted: "after",
        extra: 123,
      },
    })
  })
})