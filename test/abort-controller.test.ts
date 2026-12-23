import { describe, expect, test } from "bun:test"
import { fromBytes, globalNames, Host, Runtime, type Snapshot, toBytes } from "../src/index.js"

const value = async (code: string, globals?: Parameters<typeof Runtime.make>[0]) => {
  const result = await Runtime.make(globals).execute(code)
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return result.value
}

const error = async (code: string, globals?: Parameters<typeof Runtime.make>[0]) => {
  const result = await Runtime.make(globals).execute(code)
  if (result.ok) throw new Error(`expected failure, got value ${JSON.stringify(result.value)}`)
  return result.error
}

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms))

describe("DOMException", () => {
  test("exposed in globalNames and follows WebIDL construction and codes", async () => {
    expect(globalNames.has("DOMException")).toBe(true)
    expect(globalNames.has("AbortController")).toBe(true)
    expect(globalNames.has("AbortSignal")).toBe(true)
    expect(
      await value(`
        const d0 = new DOMException()
        const d1 = new DOMException("boom")
        const d2 = new DOMException("aborted", "AbortError")
        const d3 = new DOMException(undefined, "TimeoutError")
        const d4 = new DOMException("custom", "CustomError")
        const d5 = new DOMException({ toString: () => "m" }, { toString: () => "NetworkError" })
        const threw = (fn) => { try { fn(); return false } catch (e) { return e.name } }
        return {
          len: DOMException.length,
          d0: [d0.message, d0.name, d0.code, d0 instanceof DOMException, d0 instanceof Error, Error.isError(d0)],
          d1: [d1.message, d1.name, d1.code],
          d2: [d2.message, d2.name, d2.code, d2.toString(), Object.prototype.toString.call(d2)],
          d3: [d3.message, d3.name, d3.code],
          d4: [d4.message, d4.name, d4.code],
          d5: [d5.message, d5.name, d5.code],
          constants: [DOMException.ABORT_ERR, DOMException.TIMEOUT_ERR, DOMException.prototype.ABORT_ERR],
          requiresNew: threw(() => DOMException("x")),
          protoCode: threw(() => DOMException.prototype.code),
          stackStarts: d2.stack.startsWith("AbortError: aborted\\n    at "),
          protoChain: Object.getPrototypeOf(DOMException) === Error,
        }
      `),
    ).toEqual({
      len: 0,
      d0: ["", "Error", 0, true, true, true],
      d1: ["boom", "Error", 0],
      d2: ["aborted", "AbortError", 20, "AbortError: aborted", "[object DOMException]"],
      d3: ["", "TimeoutError", 23],
      d4: ["custom", "CustomError", 0],
      d5: ["m", "NetworkError", 19],
      constants: [20, 23, 20],
      requiresNew: "TypeError",
      protoCode: "TypeError",
      stackStarts: true,
      protoChain: true,
    })
  })

  test("crosses to and from host (including re-prototyped brand) and survives structuredClone", async () => {
    const received: Array<unknown> = []
    const crossRealm = Object.setPrototypeOf(new DOMException("cross", "TimeoutError"), {})
    const crossErr = Object.setPrototypeOf(new DOMException("crossErr", "AbortError"), Object.create(Error.prototype))
    const result = await value(
      `
        const fromHost = get("timeout")
        const fromCross = get("cross")
        const fromCrossErr = get("crossErr")
        const forged = get("forged")
        const proxied = get("proxied")
        send(new DOMException("stop", "AbortError"))
        let rejected = null
        try { await fail() } catch (e) { rejected = [e instanceof DOMException, e.name, e.message, e.code] }
        const cloned = structuredClone(new DOMException("copy", "TimeoutError"))
        const cloneAbort = (() => { try { structuredClone(new AbortController().signal); return null } catch (e) { return e.message } })()
        const cloneCtrl = (() => { try { structuredClone(new AbortController()); return null } catch (e) { return e.message } })()
        return {
          fromHost: [fromHost instanceof DOMException, fromHost instanceof Error, fromHost.name, fromHost.message, fromHost.code],
          fromCross: [fromCross instanceof DOMException, fromCross.name, fromCross.message, fromCross.code],
          fromCrossErr: [fromCrossErr instanceof DOMException, fromCrossErr.name, fromCrossErr.message, fromCrossErr.code],
          forgedIsDom: forged instanceof DOMException,
          proxiedIsDom: proxied instanceof DOMException,
          rejected,
          cloned: [cloned instanceof DOMException, cloned.name, cloned.message, cloned.code],
          cloneAbort,
          cloneCtrl,
        }
      `,
      {
        globals: () => ({
          get: Host.fn(([kind]) => {
            if (kind === "timeout") return new DOMException("The operation timed out.", "TimeoutError")
            if (kind === "cross") return crossRealm
            if (kind === "crossErr") return crossErr
            if (kind === "forged") return Object.create(DOMException.prototype)
            return new Proxy(new DOMException("x", "AbortError"), {})
          }),
          send: Host.fn(([err]) => {
            received.push(err)
          }),
          fail: Host.fn(() => Promise.reject(new DOMException("The operation was aborted.", "AbortError")), {
            type: "async",
          }),
        }),
      },
    )
    expect(result).toEqual({
      fromHost: [true, true, "TimeoutError", "The operation timed out.", 23],
      fromCross: [true, "TimeoutError", "cross", 23],
      fromCrossErr: [true, "AbortError", "crossErr", 20],
      forgedIsDom: false,
      proxiedIsDom: false,
      rejected: [true, "AbortError", "The operation was aborted.", 20],
      cloned: [true, "TimeoutError", "copy", 23],
      cloneAbort: "DataCloneError: an AbortSignal could not be cloned.",
      cloneCtrl: "DataCloneError: an AbortController could not be cloned.",
    })
    expect(received).toHaveLength(1)
    expect(received[0]).toBeInstanceOf(DOMException)
    expect((received[0] as DOMException).name).toBe("AbortError")
    expect((received[0] as DOMException).message).toBe("stop")
  })

  test("supports subclassing", async () => {
    expect(
      await value(`
        class MyDom extends DOMException {}
        const e = new MyDom("hi", "AbortError")
        return [e instanceof MyDom, e instanceof DOMException, e instanceof Error, e.name, e.message, e.code]
      `),
    ).toEqual([true, true, true, "AbortError", "hi", 20])
  })
})

describe("AbortController and AbortSignal", () => {
  test("constructors, brands, tags, inspect, and JSON.stringify", async () => {
    const logs: Array<string> = []
    const res = await Runtime.make().execute(`
      const c = new AbortController()
      const s = c.signal
      console.log(c, s)
      const threw = (fn) => { try { fn(); return null } catch (e) { return e.name } }
      return {
        inst: [c instanceof AbortController, s instanceof AbortSignal],
        sameSignal: c.signal === s,
        initial: [s.aborted, s.reason, s.onabort],
        tags: [Object.prototype.toString.call(c), Object.prototype.toString.call(s)],
        lengths: [AbortController.length, AbortSignal.length, AbortController.prototype.abort.length, AbortSignal.abort.length, AbortSignal.timeout.length, AbortSignal.any.length],
        errors: [
          threw(() => AbortController()),
          threw(() => new AbortSignal()),
          threw(() => AbortSignal()),
          threw(() => Object.getOwnPropertyDescriptor(AbortSignal.prototype, "aborted").get.call({})),
          threw(() => AbortController.prototype.abort.call({})),
        ],
        json: [JSON.stringify(c), JSON.stringify(s)],
      }
    `)
    if (!res.ok) throw new Error(res.error.message)
    logs.push(...(res.logs ?? []))
    expect(res.value).toEqual({
      inst: [true, true],
      sameSignal: true,
      initial: [false, null, null],
      tags: ["[object AbortController]", "[object AbortSignal]"],
      lengths: [0, 0, 0, 0, 1, 1],
      errors: ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
      json: ["{}", "{}"],
    })
    expect(logs[0]).toContain("AbortController")
    expect(logs[0]).toContain("AbortSignal")
  })

  test("abort reasons, idempotency, throwIfAborted, and AbortSignal.abort", async () => {
    expect(
      await value(`
        const c1 = new AbortController()
        c1.signal.throwIfAborted()
        c1.abort()
        const firstReason = c1.signal.reason
        c1.abort("second")
        const c2 = new AbortController()
        c2.abort(null)
        const c3 = new AbortController()
        const obj = { code: 42 }
        c3.abort(obj)
        const pre = AbortSignal.abort("pre")
        const preDefault = AbortSignal.abort()
        const caught = (fn) => { try { fn(); return "none" } catch (e) { return e } }
        return {
          c1Aborted: c1.signal.aborted,
          c1Same: c1.signal.reason === firstReason,
          c1Reason: [firstReason instanceof DOMException, firstReason.name, firstReason.message, firstReason.code],
          c1Throws: caught(() => c1.signal.throwIfAborted()) === firstReason,
          c2: [c2.signal.aborted, c2.signal.reason, caught(() => c2.signal.throwIfAborted())],
          c3Same: caught(() => c3.signal.throwIfAborted()) === obj,
          pre: [pre.aborted, pre.reason, caught(() => pre.throwIfAborted())],
          preDefault: [preDefault.aborted, preDefault.reason instanceof DOMException, preDefault.reason.name],
        }
      `),
    ).toEqual({
      c1Aborted: true,
      c1Same: true,
      c1Reason: [true, "AbortError", "The operation was aborted.", 20],
      c1Throws: true,
      c2: [true, null, null],
      c3Same: true,
      pre: [true, "pre", "pre"],
      preDefault: [true, true, "AbortError"],
    })
  })

  test("listeners: order, onabort replacement, once, capture, dedup, options.signal, handleEvent, mutation during dispatch", async () => {
    expect(
      await value(`
        const log = []
        const c = new AbortController()
        const s = c.signal
        const f1 = function (e) {
          log.push(["f1", this === s, e.type, e.target === s, e.currentTarget === s, e.bubbles, e.cancelable, e.isTrusted])
          s.removeEventListener("abort", removedDuring)
          s.addEventListener("abort", () => log.push(["addedDuring"]))
          c.abort("reentrant")
        }
        const removedDuring = () => log.push(["removedDuring"])
        const onA = () => log.push(["onA"])
        const onB = () => log.push(["onB"])
        const cap = () => log.push(["cap"])
        const onceFn = () => log.push(["once"])
        const handleObj = { tag: "h", handleEvent(e) { log.push(["handle", this.tag, e.type]) } }

        s.addEventListener("abort", f1)
        s.addEventListener("abort", f1) // duplicate ignored
        s.onabort = onA
        s.addEventListener("abort", onB) // distinct from onabort slot
        s.onabort = onB // replaces onA in place
        s.addEventListener("abort", removedDuring)
        s.addEventListener("abort", cap, true)
        s.addEventListener("abort", cap, { capture: false })
        s.removeEventListener("abort", cap, true)
        s.addEventListener("abort", onceFn, { once: true })
        s.addEventListener("abort", handleObj)
        s.addEventListener("other", () => log.push(["other"]))
        s.addEventListener("abort", null)

        const rm = new AbortController()
        s.addEventListener("abort", () => log.push(["rm"]), { signal: rm.signal })
        s.addEventListener("abort", () => log.push(["preRm"]), { signal: AbortSignal.abort() })
        s.addEventListener("abort", () => log.push(["selfRm"]), { signal: s })
        rm.abort()

        c.abort("done")
        c.abort("again")
        s.addEventListener("abort", () => log.push(["afterAbort"]))

        const cClear = new AbortController()
        cClear.signal.onabort = () => log.push(["nope"])
        cClear.signal.onabort = 123
        const clearedIsNull = cClear.signal.onabort === null
        cClear.abort()

        const badRemove = (() => { try { cClear.signal.removeEventListener("abort", 123); return null } catch (e) { return e.name } })()
        return { log, clearedIsNull, badRemove }
      `),
    ).toEqual({
      log: [
        ["f1", true, "abort", true, true, false, false, true],
        ["onB"],
        ["onB"],
        ["cap"],
        ["once"],
        ["handle", "h", "abort"],
      ],
      clearedIsNull: true,
      badRemove: "TypeError",
    })
  })

  test("throwing listener is reported as a warning without stopping subsequent listeners or throwing out of abort()", async () => {
    const res = await Runtime.make().execute(`
      const c = new AbortController()
      const seen = []
      c.signal.addEventListener("abort", () => { seen.push(1); throw new Error("boom") })
      c.signal.addEventListener("abort", () => { seen.push(2) })
      c.abort()
      seen.push(3)
      return seen
    `)
    if (!res.ok) throw new Error(res.error.message)
    expect(res.value).toEqual([1, 2, 3])
    expect(res.warnings?.length).toBe(1)
    expect(res.warnings?.[0]?.message).toContain("Error: boom")
  })

  test("AbortSignal.any: iterables, already-aborted, cascading order, nested, duplicates, validation", async () => {
    expect(
      await value(`
        const empty = AbortSignal.any([])
        const pre = AbortSignal.any([new AbortController().signal, AbortSignal.abort("first"), AbortSignal.abort("second")])
        const c1 = new AbortController()
        const c2 = new AbortController()
        function* gen() { yield c1.signal; yield c1.signal; yield c2.signal }
        const mid = AbortSignal.any(gen())
        const outer = AbortSignal.any(new Set([mid]))
        const order = []
        c1.signal.addEventListener("abort", () => order.push(["c1", mid.aborted, outer.aborted]))
        mid.addEventListener("abort", () => order.push(["mid", mid.reason]))
        outer.addEventListener("abort", () => order.push(["outer", outer.reason]))
        c1.abort("why")
        c2.abort("later")
        const threw = (fn) => { try { fn(); return null } catch (e) { return e.name } }
        return {
          empty: empty.aborted,
          pre: [pre.aborted, pre.reason],
          order,
          midReason: mid.reason,
          outerReason: outer.reason,
          bad: [
            threw(() => AbortSignal.any()),
            threw(() => AbortSignal.any(null)),
            threw(() => AbortSignal.any(123)),
            threw(() => AbortSignal.any([{}])),
          ],
        }
      `),
    ).toEqual({
      empty: false,
      pre: [true, "first"],
      order: [
        ["c1", true, true],
        ["mid", "why"],
        ["outer", "why"],
      ],
      midReason: "why",
      outerReason: "why",
      bad: ["TypeError", "TypeError", "TypeError", "TypeError"],
    })
  })
})

describe("AbortSignal.timeout", () => {
  test("validates delay arguments and is not synchronously aborted for 0", async () => {
    expect(
      await value(`
        const s0 = AbortSignal.timeout(0)
        const sNegFrac = AbortSignal.timeout(-0.5)
        const sStr = AbortSignal.timeout("1000")
        const sync = [s0.aborted, sNegFrac.aborted, sStr.aborted]
        await Promise.resolve()
        const micro = s0.aborted
        const threw = (fn) => { try { fn(); return null } catch (e) { return e.name } }
        return {
          sync,
          micro,
          bad: [
            threw(() => AbortSignal.timeout()),
            threw(() => AbortSignal.timeout(-1)),
            threw(() => AbortSignal.timeout(NaN)),
            threw(() => AbortSignal.timeout(Infinity)),
            threw(() => AbortSignal.timeout(-Infinity)),
            threw(() => AbortSignal.timeout(Number.MAX_SAFE_INTEGER + 1)),
          ],
        }
      `),
    ).toEqual({
      sync: [false, false, false],
      micro: false,
      bad: ["TypeError", "TypeError", "TypeError", "TypeError", "TypeError", "TypeError"],
    })
  })

  test("fires TimeoutError on listener and via AbortSignal.any, and does not keep an un-listened signal alive", async () => {
    expect(
      await value(`
        const s = AbortSignal.timeout(15)
        const c = AbortSignal.any([s])
        return await new Promise((resolve) => {
          c.addEventListener("abort", () => {
            resolve([s.aborted, c.aborted, c.reason === s.reason, s.reason instanceof DOMException, s.reason.name, s.reason.code])
          })
        })
      `),
    ).toEqual([true, true, true, true, "TimeoutError", 23])

    // Un-listened long timeout does not block returning immediately.
    const start = Date.now()
    expect(await value(`const s = AbortSignal.timeout(60_000); return s.aborted`)).toBe(false)
    expect(Date.now() - start).toBeLessThan(2_000)

    // Un-listened long timeout does not prevent stuck-promise detection.
    const stuckStart = Date.now()
    const stuck = await error(`const s = AbortSignal.timeout(60_000); await new Promise(() => {})`)
    expect(stuck.message).toContain("can never settle")
    expect(Date.now() - stuckStart).toBeLessThan(2_000)

    // Removing the only listener drops the wakeup.
    const rmStart = Date.now()
    const rmStuck = await error(`
      const s = AbortSignal.timeout(60_000)
      const fn = () => {}
      s.addEventListener("abort", fn)
      s.removeEventListener("abort", fn)
      await new Promise(() => {})
    `)
    expect(rmStuck.message).toContain("can never settle")
    expect(Date.now() - rmStart).toBeLessThan(2_000)
  })

  test("lazily reports aborted after a host call completes past deadline, and respects limits.timeoutMs", async () => {
    expect(
      await value(
        `
          const s = AbortSignal.timeout(10)
          const c = AbortSignal.any([s])
          await wait(40)
          return [s.aborted, c.aborted, s.reason.name]
        `,
        { globals: () => ({ wait: Host.fn(([ms]) => sleep(ms as number), { type: "async" }) }) },
      ),
    ).toEqual([true, true, "TimeoutError"])

    expect(
      await value(
        `
          const c = new AbortController()
          let fired = false
          c.signal.addEventListener("abort", () => { fired = true }, { signal: AbortSignal.timeout(10) })
          await wait(35)
          c.abort()
          return fired
        `,
        { globals: () => ({ wait: Host.fn(([ms]) => sleep(ms as number), { type: "async" }) }) },
      ),
    ).toBe(false)

    const timedOut = await Runtime.make({ limits: { timeoutMs: 25 } }).execute(`
      const s = AbortSignal.timeout(60_000)
      await new Promise((r) => s.addEventListener("abort", r))
    `)
    expect(timedOut.ok).toBe(false)
    if (!timedOut.ok) expect(timedOut.error.kind).toBe("TimeoutExceeded")
  })

  test("throws TypeError when setTimeout is unavailable on the host", async () => {
    const host = globalThis as { setTimeout?: unknown }
    const saved = host.setTimeout
    try {
      delete host.setTimeout
      const err = await error(`AbortSignal.timeout(10)`)
      expect(err.message).toContain("TypeError")
      expect(err.message).toContain("not available")
    } finally {
      host.setTimeout = saved
    }
  })
})

describe("AbortSignal host boundary", () => {
  test("program AbortSignal crosses as a real host AbortSignal and propagates abort + reason", async () => {
    const seen: Array<AbortSignal> = []
    const release = Promise.withResolvers<void>()
    const res = await value(
      `
        const c = new AbortController()
        const p1 = call({ signal: c.signal })
        const p2 = call({ signal: c.signal })
        await pause()
        c.abort(new DOMException("cancelled", "AbortError"))
        const out = await Promise.all([p1, p2])
        const pre = await call({ signal: AbortSignal.abort("already") })
        const uncross = new AbortController()
        const pu = call({ signal: uncross.signal })
        uncross.abort(() => {})
        const u = await pu
        const getter = new AbortController()
        const pg = call({ signal: getter.signal })
        getter.abort({ get x() { return 1 } })
        const g = await pg
        return { out, pre, u, g }
      `,
      {
        globals: () => ({
          pause: Host.fn(() => release.promise, { type: "async" }),
          call: Host.fn(
            ([init]) => {
              const signal = (init as { signal: AbortSignal }).signal
              expect(signal).toBeInstanceOf(AbortSignal)
              seen.push(signal)
              if (seen.length === 2) release.resolve()
              if (signal.aborted) {
                return signal.reason instanceof DOMException
                  ? ["dom", signal.reason.name, signal.reason.message]
                  : signal.reason
              }
              return new Promise((resolve) => {
                signal.addEventListener(
                  "abort",
                  () =>
                    resolve(
                      signal.reason instanceof DOMException
                        ? ["dom", signal.reason.name, signal.reason.message]
                        : signal.reason,
                    ),
                  { once: true },
                )
              })
            },
            { type: "async" },
          ),
        }),
      },
    )
    expect(seen[0]).toBe(seen[1])
    expect(res).toEqual({
      out: [
        ["dom", "AbortError", "cancelled"],
        ["dom", "AbortError", "cancelled"],
      ],
      pre: "already",
      u: ["dom", "AbortError", expect.any(String)],
      g: ["dom", "AbortError", expect.any(String)],
    })
  })

  test("AbortSignal.timeout aborts an in-flight async host call without any VM listeners", async () => {
    expect(
      await value(
        `
          try {
            await fetchLike({ signal: AbortSignal.timeout(20) })
            return "completed"
          } catch (e) {
            return [e instanceof DOMException, e.name, e.code]
          }
        `,
        {
          globals: () => ({
            fetchLike: Host.fn(
              ([init]) => {
                const signal = (init as { signal: AbortSignal }).signal
                return new Promise((_, reject) => {
                  signal.addEventListener("abort", () => reject(signal.reason), { once: true })
                })
              },
              { type: "async" },
            ),
          }),
        },
      ),
    ).toEqual([true, "TimeoutError", 23])
  })

  test("AbortController cannot cross to host and host AbortSignal cannot cross into program", async () => {
    const err1 = await error(`send(new AbortController())`, { globals: () => ({ send: Host.fn(() => {}) }) })
    expect(err1.message).toContain("AbortController")
    expect(err1.message).toContain("cannot be passed to the host")

    const err2 = await error(`recv()`, { globals: () => ({ recv: Host.fn(() => new AbortController().signal) }) })
    expect(err2.message).toContain("AbortSignal")
    expect(err2.message).toContain("cannot hold")

    const err3 = await error(`recv()`, { globals: () => ({ recv: Host.fn(() => AbortSignal.prototype) }) })
    expect(err3.message).toContain("cannot hold")
  })

  test("aborting between queuing an async host call and awaiting delivers an aborted signal", async () => {
    expect(
      await value(
        `
          const c = new AbortController()
          const p = check(c.signal)
          c.abort("before-launch")
          return await p
        `,
        {
          globals: () => ({
            check: Host.fn(([signal]) => {
              const s = signal as AbortSignal
              return [s.aborted, s.reason]
            }, { type: "async" }),
          }),
        },
      ),
    ).toEqual([true, "before-launch"])
  })
})

describe("AbortController durability and sessions", () => {
  test("suspend and resume preserves AbortController, listeners, AbortSignal.any, and idempotent host signal link", async () => {
    let calls = 0
    let resumeGate!: () => void
    const started = Promise.withResolvers<void>()
    const runtime = Runtime.make({
      globals: () => ({
        gate: Host.fn(
          () => {
            started.resolve()
            return new Promise<void>((resolve) => {
              resumeGate = resolve
            })
          },
          { type: "async", idempotent: true },
        ),
        watch: Host.fn(
          ([init]) => {
            calls++
            const signal = (init as { signal: AbortSignal }).signal
            return new Promise((resolve) => {
              if (signal.aborted) return resolve(["aborted", signal.reason])
              signal.addEventListener("abort", () => resolve(["aborted", signal.reason]), { once: true })
            })
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const prog = runtime.program(`
      const c = new AbortController()
      const any = AbortSignal.any([c.signal])
      const log = []
      c.signal.addEventListener("abort", () => log.push("c"))
      any.addEventListener("abort", () => log.push("any:" + any.reason))
      const p = watch({ signal: c.signal })
      await gate()
      c.abort("after-resume")
      return { log, host: await p }
    `)
    const running = prog.run()
    await started.promise
    const suspended = await prog.suspend()
    expect(suspended.ok).toBe("suspended")
    if (suspended.ok !== "suspended") return
    const bytes = toBytes(suspended.state)
    const resumed = runtime.resume(fromBytes(bytes) as Snapshot)
    const done = resumed.run()
    await sleep(10)
    resumeGate()
    const outcome = await done
    expect(calls).toBeGreaterThanOrEqual(2)
    expect(outcome).toMatchObject({ ok: true, value: { log: ["c", "any:after-resume"], host: ["aborted", "after-resume"] } })
    await running
  })

  test("suspend and resume preserves AbortSignal.timeout expiring after or during suspend", async () => {
    const started = Promise.withResolvers<void>()
    let finish!: () => void
    const runtime = Runtime.make({
      globals: () => ({
        gate: Host.fn(
          () => {
            started.resolve()
            return new Promise<void>((resolve) => {
              finish = resolve
            })
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const prog = runtime.program(`
      const s = AbortSignal.timeout(30)
      await gate()
      return [s.aborted, s.reason ? s.reason.name : null]
    `)
    const running = prog.run()
    await started.promise
    const suspended = await prog.suspend()
    if (suspended.ok !== "suspended") throw new Error("expected suspend")
    await sleep(50)
    const resumed = runtime.resume(toBytes(suspended.state))
    const done = resumed.run()
    await sleep(5)
    finish()
    expect(await done).toMatchObject({ ok: true, value: [true, "TimeoutError"] })
    await running
  })

  test("idempotent host call with AbortSignal.timeout receives an aborted signal when resumed past deadline", async () => {
    const started = Promise.withResolvers<void>()
    let attempt = 0
    let resumeSignal: AbortSignal | undefined
    const runtime = Runtime.make({
      globals: () => ({
        fetchLike: Host.fn(
          ([init]) => {
            attempt++
            const signal = (init as { signal: AbortSignal }).signal
            if (attempt === 1) {
              started.resolve()
              return new Promise(() => {})
            }
            resumeSignal = signal
            return [signal.aborted, signal.reason instanceof DOMException ? signal.reason.name : null]
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const prog = runtime.program(`return await fetchLike({ signal: AbortSignal.timeout(25) })`)
    const running = prog.run()
    await started.promise
    const suspended = await prog.suspend()
    if (suspended.ok !== "suspended") throw new Error("expected suspend")
    await sleep(45)
    const outcome = await runtime.resume(toBytes(suspended.state)).run()
    expect(outcome).toMatchObject({ ok: true, value: [true, "TimeoutError"] })
    expect(resumeSignal?.aborted).toBe(true)
    await running
  })

  test("AbortController and AbortSignal.timeout work across session cells and idle save/restore", async () => {
    const runtime = Runtime.make()
    const session = runtime.experimental.session()
    const r1 = await session.eval(`
      const c = new AbortController()
      const events = []
      c.signal.addEventListener("abort", () => events.push(c.signal.reason))
      const t = AbortSignal.timeout(30)
      return [c.signal.aborted, t.aborted]
    `)
    expect(r1).toMatchObject({ ok: true, value: [false, false] })
    const saved = await session.save()
    await sleep(50)
    const restored = runtime.experimental.restore(toBytes(saved))
    const r2 = await restored.eval(`
      c.abort("cell2")
      return [events, t.aborted, t.reason.name, AbortSignal.timeout(0).aborted]
    `)
    expect(r2).toMatchObject({ ok: true, value: [["cell2"], true, "TimeoutError", false] })
  })
})