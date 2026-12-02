import { describe, expect, test } from "bun:test"
import { Host, Runtime } from "../src/index.js"
import { HostWork } from "../src/runtime/contract.js"

// A hook that records its event, so the order of a call's life is visible.
const record = (events: Array<string>, event: string) => {
  events.push(event)
}

const result = (value: unknown) =>
  value !== null && typeof value === "object" && "status" in value
    ? (value as { readonly status: string; readonly value?: unknown })
    : undefined

describe("Host.observe for Fn (Promise API)", () => {
  test("with no hooks it is the function itself", () => {
    const fn = Host.fn(() => 1)
    expect(Host.observe(fn, {})).toBe(fn)
  })

  test("only Fn is observed", () => {
    // @ts-expect-error only Host.Fn is observed for now
    expect(() => Host.observe(Host.durableFn({ start: () => "d", wait: () => 1, cancel: () => {} }), {})).toThrow(TypeError)
    // @ts-expect-error only Host.Fn is observed for now
    expect(() => Host.observe(Host.namespace({ keys: () => [], resolve: () => Host.missing("none") }), {})).toThrow(TypeError)
  })

  test("before runs before a sync call, which blocks through it, and after sees its value", async () => {
    const events: Array<string> = []
    const keys: Array<string> = []
    const double = Host.fn(([n]: ReadonlyArray<number>) => n * 2)
    const runtime = Runtime.make({
      globals: () => ({
        double: Host.observe(double, {
          before: (call) => {
            keys.push(call.key)
            events.push(`before ${call.args[0]} path:${call.path.length}`)
          },
          after: (call, ended) => {
            keys.push(call.key)
            events.push(`after ${ended.status} ${result(ended)?.value}`)
          },
        }),
      }),
    })
    expect(await runtime.execute("return double(21) + 1")).toMatchObject({ ok: true, value: 43 })
    expect(events).toEqual(["before 21 path:0", "after success 42"])
    expect(keys).toHaveLength(2)
    expect(keys[0]).toBe(keys[1])
  })

  test("a sync call with async hooks still blocks and gives the program the value", async () => {
    const events: Array<string> = []
    const double = Host.fn(([n]: ReadonlyArray<number>) => n * 2)
    const runtime = Runtime.make({
      globals: () => ({
        double: Host.observe(double, {
          before: async () => {
            await Bun.sleep(2)
            events.push("before")
          },
          after: async () => {
            events.push("after")
          },
        }),
      }),
    })
    expect(await runtime.execute("return double(21) + 1")).toMatchObject({ ok: true, value: 43 })
    expect(events).toEqual(["before", "after"])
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
    expect(await runtime.execute("return await double(21)")).toMatchObject({ ok: true, value: 42 })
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
        if (call.args[0] === "deny") throw new Error(`${call.args[0]} denied`)
      },
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, `after ${ended.status}`),
    }
    const runtime = Runtime.make({
      globals: () => ({ sync: Host.observe(sync, hooks), async: Host.observe(async, hooks) }),
    })
    expect(await runtime.execute('try { sync("deny") } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "deny denied",
    })
    expect(await runtime.execute('try { await async("deny") } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "deny denied",
    })
    expect(events).toEqual(["before deny", "before deny"])
  })

  test("a failing Promise before stops the call with its error, and after does not run", async () => {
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
        return Promise.reject(new Error(`${call.args[0]} denied`))
      },
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, `after ${ended.status}`),
    }
    const runtime = Runtime.make({
      globals: () => ({ sync: Host.observe(sync, hooks), async: Host.observe(async, hooks) }),
    })
    expect(await runtime.execute('try { sync("deny") } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "deny denied",
    })
    expect(await runtime.execute('try { await async("deny") } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "deny denied",
    })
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
          after: (_, ended) => {
            seen = ended
            events.push(ended.status)
          },
        }),
      }),
    })
    expect(
      await runtime.execute(
        `try { open() } catch (e) {
            const c = e.cause
            return [e.message, Object.keys(e), c instanceof Error, c.code, c.errno, c.path, c.detail, c.stack]
          }`,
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
    const running = runtime.execute("const p = slow(); return [p instanceof Promise, await p]")
    await Bun.sleep(5)
    const early = [...events]
    release(7)
    const outcome = await running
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
    expect(await runtime.execute('forever(); return "done"')).toMatchObject({ ok: true, value: "done" })
    expect(events).toEqual(["before", "after interrupted"])
  })

  test("a Promise result fires after on its settlement", async () => {
    const events: Array<string> = []
    const hooks = {
      before: () => record(events, "before"),
      after: (_: Host.ObservedCall, ended: Host.CallResult) =>
        record(events, `after ${ended.status} ${result(ended)?.value ?? ""}`),
    }
    const value = Host.fn(() => Promise.resolve(3))
    const fail = Host.fn(() => Promise.reject(new Error("nope")))
    const hang = Host.fn(() => new Promise(() => {}))
    const runtime = Runtime.make({
      globals: () => ({
        value: Host.observe(value, hooks),
        fail: Host.observe(fail, hooks),
        hang: Host.observe(hang, hooks),
      }),
    })
    expect(await runtime.execute("return (await value()) + 1")).toMatchObject({ ok: true, value: 4 })
    expect(await runtime.execute('try { await fail() } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "nope",
    })
    expect(await runtime.execute('hang(); return "done"')).toMatchObject({ ok: true, value: "done" })
    expect(events).toEqual(["before", "after success 3", "before", "after failure ", "before", "after interrupted "])
  })

  test("a sync call whose HostWork settles blocks and gives the program its value", async () => {
    const events: Array<string> = []
    const work = new HostWork((_, done) => void done({ ok: true, value: 9 }))
    const blocked = Host.fn(() => work)
    const runtime = Runtime.make({
      globals: () => ({
        blocked: Host.observe(blocked, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status} ${result(ended)?.value}`),
        }),
      }),
    })
    expect(await runtime.execute("const v = blocked(); return [v instanceof Promise, v]")).toMatchObject({
      ok: true,
      value: [false, 9],
    })
    expect(events).toEqual(["before", "after success 9"])
  })

  test("a sync call whose HostWork yields a pending value gives the program a promise, and after waits for it", async () => {
    const events: Array<string> = []
    const later = Host.fn(() => new HostWork((_, done) => void done({ ok: true, value: Promise.resolve(5) })))
    const runtime = Runtime.make({
      globals: () => ({
        later: Host.observe(later, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, `after ${ended.status} ${result(ended)?.value}`),
        }),
      }),
    })
    expect(await runtime.execute("const p = later(); return [p instanceof Promise, await p]")).toMatchObject({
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
      () => {
        const attempt = attempts++
        return attempt === 0 ? new Promise(() => {}) : Promise.resolve("ok")
      },
      { type: "async", idempotent: true },
    )
    const runtime = Runtime.make({
      globals: () => ({
        step: Host.observe(step, {
          before: (call) => {
            keys.push(call.key)
            events.push("before")
          },
          after: (call, ended) => {
            keys.push(call.key)
            events.push(`after ${ended.status}`)
          },
        }),
      }),
    })
    const program = runtime.program("return await step()", { runId: "r" })
    const running = program.run()
    await Bun.sleep(5)
    const suspended = await program.suspend()
    expect(await running).toBe(suspended)
    expect(events).toEqual(["before"])
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(await runtime.resume(suspended.state).run()).toMatchObject({ ok: true, value: "ok" })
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
      await runtime.execute(`const value = await thing(1)
          const names = Object.keys(thing)
          const built = new thing(2)
          return [value.n, names, built.n, thing.name, thing.length, thing.start(), thing.stop(), take(open().read)]`),
    ).toMatchObject({
      ok: true,
      value: [1, ["start", "stop"], 2, "given", 2, "started", "stopped", true],
    })
    expect(Host.observe(call, {})).toBe(call)
    const observed = Host.observe(call, { before: () => {} })
    expect(observed).not.toBe(call)
    expect(observed.type).toBe("sync-thenable")
    expect(observed.constructible).toBe(true)
    expect(observed.takesFunctions).toBe(false)
    expect(observed.source).toBe(given)
    expect(observed.properties).toBe(call.properties)
  })

  test("an observed call carries no context, in its type or its object", async () => {
    let seen: Host.ObservedCall | undefined
    const runtime = Runtime.make({
      globals: () => ({
        read: Host.observe(Host.fn(() => 1), {
          before: (call) => {
            seen = call
            // @ts-expect-error the Promise API's observed call has no run context
            void call.context
          },
        }),
      }),
    })
    expect(await runtime.execute("return read()")).toMatchObject({ ok: true, value: 1 })
    if (seen === undefined) throw new Error("expected an observed call")
    expect("context" in seen).toBe(false)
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
    expect(await runtime.execute('slow(); return "done"')).toMatchObject({ ok: true, value: "done" })
    expect(events).toEqual(["before", "after interrupted"])
  })

  test("observing does not change the snapshot's host identity", async () => {
    const snapshot = { encode: (value: unknown) => value, decode: (data: unknown) => data }
    const hold = Host.fn(() => new Promise(() => {}), { type: "async", idempotent: true, snapshot })
    const suspendWith = async (fn: Host.Fn) => {
      const runtime = Runtime.make({ globals: () => ({ hold: fn }) })
      const program = runtime.program("return await hold()", { runId: "r" })
      const running = program.run()
      await Bun.sleep(5)
      const suspended = await program.suspend()
      await running
      if (!("state" in suspended)) throw new Error("expected a suspended run")
      return suspended.state.header.hosts
    }
    expect(await suspendWith(Host.observe(hold, { before: () => {} }))).toBe(await suspendWith(hold))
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
    expect(await runtime.execute('slow(); return "done"')).toMatchObject({ ok: true, value: "done" })
    expect(finished).toBe(true)
    expect(events).toEqual(["before", "call", "after interrupted"])
  })
})
