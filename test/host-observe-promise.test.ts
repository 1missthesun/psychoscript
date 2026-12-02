import { describe, expect, test } from "bun:test"
import { Host, Runtime, toBytes } from "../src/index.js"
import { HostDefect, HostWork, Interrupted, type Settled } from "../src/runtime/contract.js"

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
    const observed: Host.Observed<typeof call> = Host.observe(call, { before: () => {} })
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

  test("a rejected Promise from a sync or async Fn reaches after as a failure", async () => {
    const events: Array<string> = []
    const after = (_: Host.ObservedCall, ended: Host.CallResult) =>
      record(events, ended.status === "failure" ? "failure " + (ended.error as Error).message : ended.status)
    const runtime = Runtime.make({
      globals: () => ({
        syncNope: Host.observe(Host.fn(() => Promise.reject(new Error("sync nope"))), { after }),
        asyncNope: Host.observe(Host.fn(() => Promise.reject(new Error("async nope")), { type: "async" }), { after }),
      }),
    })
    expect(await runtime.execute('try { await syncNope() } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "sync nope",
    })
    expect(await runtime.execute('try { await asyncNope() } catch (e) { return e.message }')).toMatchObject({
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
          after: (_, ended) =>
            record(events, ended.status === "failure" ? "failure " + (ended.error as Error).message : ended.status),
        }),
      }),
    })
    expect(await runtime.execute('try { await thrower() } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "thrown async",
    })
    expect(await runtime.execute("\nthrower()")).toMatchObject({
      ok: false,
      error: { kind: "ExecutionFailure", message: "Error: thrown async\n    at <program>:2:1", location: { line: 2, column: 1 } },
    })
    expect(events).toEqual(["failure thrown async", "failure thrown async"])
  })

  test("interrupting an async Fn reports interrupted to after", async () => {
    const events: Array<string> = []
    const hang = Host.fn(() => new Promise(() => {}), { type: "async" })
    const runtime = Runtime.make({
      globals: () => ({
        hang: Host.observe(hang, {
          before: () => record(events, "before"),
          after: (_, ended) => record(events, "after " + ended.status),
        }),
      }),
    })
    const controller = new AbortController()
    const running = runtime.execute("await hang()", { signal: controller.signal })
    await Bun.sleep(5)
    controller.abort()
    await expect(running).rejects.toMatchObject({ name: "AbortError" })
    expect(events).toEqual(["before", "after interrupted"])
  })

  test("before-only and after-only hooks cover success, failure and a pending Promise", async () => {
    const events: Array<string> = []
    const ok = Host.fn(() => 1)
    const bad = Host.fn(() => {
      throw new Error("nope")
    })
    const later = Host.fn(() => Promise.resolve(2))
    const beforeOnly = (name: string) => ({ before: () => record(events, "before " + name) })
    const afterOnly = (name: string) => ({
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, "after " + name + " " + ended.status),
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
    expect(await runtime.execute("return [beforeOk(), afterOk(), await afterLater(), await beforeLater()]")).toMatchObject({
      ok: true,
      value: [1, 1, 2, 2],
    })
    expect(await runtime.execute('try { beforeBad() } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "nope",
    })
    expect(await runtime.execute('try { afterBad() } catch (e) { return e.message }')).toMatchObject({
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
    const slow = Host.fn(async () => "value", { type: "async" })
    const runtime = Runtime.make({
      globals: () => ({
        slow: Host.observe(slow, {
          before: async () => {
            started.resolve()
            await release.promise
          },
        }),
      }),
    })
    const program = runtime.program("return await slow()", { runId: "r" })
    const running = program.run()
    await started.promise
    await expect(program.suspend()).rejects.toBeInstanceOf(Runtime.SuspendError)
    release.resolve()
    expect(await running).toMatchObject({ ok: true, value: "value" })
  })

  test("nested observations run their hooks inside out", async () => {
    const events: Array<string> = []
    const hook = (name: string) => ({
      before: () => record(events, name + " before"),
      after: (_: Host.ObservedCall, ended: Host.CallResult) => record(events, name + " after " + ended.status),
    })
    const inner = Host.fn(([n]: ReadonlyArray<number>) => n * 2)
    const runtime = Runtime.make({
      globals: () => ({ nested: Host.observe(Host.observe(inner, hook("inner")), hook("outer")) }),
    })
    expect(await runtime.execute("return nested(21)")).toMatchObject({ ok: true, value: 42 })
    expect(events).toEqual(["outer before", "inner before", "inner after success", "outer after success"])
  })

  test("a hand-built Fn's HostWork settles with done, failure, a defect or an interruption", async () => {
    const made = (type: "sync" | "async", settled: Settled) =>
      new Host.Fn(() => new HostWork((_, done) => void done(settled)), type, false, undefined)
    const events: Array<string> = []
    const hook = {
      before: () => record(events, "before"),
      after: (_: Host.ObservedCall, ended: Host.CallResult) =>
        record(events, ended.status === "failure" ? "after failure " + (ended.error as Error).message : "after " + ended.status),
    }
    const runtime = Runtime.make({
      globals: () => ({
        done: Host.observe(made("sync", { ok: true, value: 1 }), hook),
        failed: Host.observe(made("sync", { ok: false, error: new Error("normal fail") }), hook),
        defective: Host.observe(made("async", { ok: false, error: new HostDefect(new Error("defective")) }), hook),
        interrupted: Host.observe(made("async", { ok: false, error: new Interrupted() }), hook),
      }),
    })
    expect(await runtime.execute("return done()")).toMatchObject({ ok: true, value: 1 })
    expect(await runtime.execute("\nfailed()")).toMatchObject({
      ok: false,
      error: { kind: "ExecutionFailure", message: "Error: normal fail\n    at <program>:2:1", location: { line: 2, column: 1 } },
    })
    expect(await runtime.execute("\ndefective()")).toMatchObject({
      ok: false,
      error: { kind: "ExecutionFailure", message: "Error: defective\n    at <program>:2:1", location: { line: 2, column: 1 } },
    })
    await expect(runtime.execute("interrupted()")).rejects.toMatchObject({ name: "AbortError" })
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

  test("a sync-thenable Fn returning a Promise gives the program a promise that after follows", async () => {
    const events: Array<string> = []
    const runtime = Runtime.make({
      globals: () => ({
        thenable: Host.observe(Host.fn(([n]: ReadonlyArray<number>) => Promise.resolve(n), { type: "sync-thenable" }), {
          after: (_, ended) => record(events, "after " + ended.status + " " + result(ended)?.value),
        }),
      }),
    })
    expect(await runtime.execute("const p = thenable(3); return [p instanceof Promise, await p]")).toMatchObject({
      ok: true,
      value: [true, 3],
    })
    expect(events).toEqual(["after success 3"])
  })

  test("snapshot hooks keep an observed function's value through a suspend", async () => {
    const waiting = Promise.withResolvers<void>()
    const gate = Promise.withResolvers<void>()
    let encodes = 0
    let decodes = 0
    const makeWorker = (id: string) =>
      Object.assign((msg: string) => id + ":" + msg, { id, close: () => "closed:" + id })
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
            { before: () => {} },
          ),
          pause: Host.fn(
            () =>
              hang
                ? new Promise<void>((resolve) => {
                    waiting.resolve()
                    void gate.promise.then(() => resolve())
                  })
                : Promise.resolve(),
            { type: "async", idempotent: true },
          ),
        }),
      })
    const program = make(true).program(
      ["const w = spawn('w7')", "const before = w('one')", "await pause()", "return [before, w('two'), w.close(), w.id]"].join(
        "\n",
      ),
    )
    const running = program.run()
    await waiting.promise
    const suspended = await program.suspend()
    expect(await running).toBe(suspended)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(await make(false).resume(toBytes(suspended.state)).run()).toMatchObject({
      ok: true,
      value: ["w7:one", "w7:two", "closed:w7", "w7"],
    })
    expect(encodes).toBeGreaterThan(0)
    expect(decodes).toBeGreaterThan(0)
  })

  test("an async after hook on a synchronous throw completes before the original error reaches the program", async () => {
    const events: Array<string> = []
    const throwing = Host.fn(() => {
      throw new Error("boom")
    })
    const runtime = Runtime.make({
      globals: () => ({
        throwing: Host.observe(throwing, {
          after: async () => {
            events.push("after start")
            await Bun.sleep(10)
            events.push("after end")
          },
        }),
      }),
    })
    expect(await runtime.execute('try { throwing() } catch (e) { return e.message }')).toMatchObject({
      ok: true,
      value: "boom",
    })
    expect(events).toEqual(["after start", "after end"])
  })

  test("a Promise a sync Fn leaves pending is observed before its work starts", async () => {
    const rejections: Array<unknown> = []
    const listener = (reason: unknown) => rejections.push(reason)
    process.on("unhandledRejection", listener)
    try {
      const call = {
        key: "test:0",
        suspending: () => false,
        signal: new AbortController().signal,
        context: undefined,
      }
      const sync = Host.observe(Host.fn(() => Promise.reject(new Error("sync early"))), { after: () => {} })
      const thenable = Host.observe(Host.fn(() => Promise.reject(new Error("thenable early")), { type: "sync-thenable" }), {
        after: () => {},
      })
      // Never start the work the driver would: the Promise is already rejected, and `pending` is what observes it.
      for (const fn of [sync, thenable]) fn.run([], call)
      await Bun.sleep(20)
      expect(rejections).toEqual([])
    } finally {
      process.off("unhandledRejection", listener)
    }
  })
})
