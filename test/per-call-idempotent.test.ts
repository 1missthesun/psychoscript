import { describe, expect, test } from "bun:test"
import { Effect, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/index.js"
import { Host as EffectHost, Runtime as EffectRuntime, toBytes as effectToBytes } from "../src/effect/index.js"

// A host function's idempotency can be decided per call from its arguments: the decision is made once, when the call
// is queued, and saved with it, so a resume keeps it without calling the predicate again.

const latch = () => {
  let resolve!: () => void
  const promise = new Promise<void>((done) => (resolve = done))
  return { promise, resolve }
}

const requestOptions = (hold: { decisions: number; predicate?: (args: ReadonlyArray<unknown>) => boolean }) => ({
  type: "async" as const,
  idempotent: (args: ReadonlyArray<unknown>) => {
    hold.decisions += 1
    return hold.predicate === undefined ? args[0] === "GET" : hold.predicate(args)
  },
})

/** A runtime whose `request(method, url)` hangs (until released) or answers, recording each call's key. */
const promiseCase = (hold: { hang?: boolean; predicate?: (args: ReadonlyArray<unknown>) => boolean }) => {
  const calls: Array<string> = []
  const gates: Array<() => void> = []
  const reached = latch()
  const state = { decisions: 0, predicate: hold.predicate }
  const runtime = Runtime.make({
    globals: () => ({
      request: Host.fn(
        ([method, url], call) => {
          calls.push(`${String(method)} ${String(url)} ${call.key}`)
          reached.resolve()
          if (!hold.hang) return `${String(method)}:${String(url)}`
          return new Promise<unknown>((resolve) =>
            gates.push(() => resolve(`${String(method)}:${String(url)}`)),
          )
        },
        requestOptions(state),
      ),
    }),
  })
  return {
    runtime,
    calls,
    reached: reached.promise,
    decisions: () => state.decisions,
    release: () => gates.shift()?.(),
  }
}

/** The Effect API's version: the same host function, with the same hang-and-release gate. */
const effectCase = (hold: { hang?: boolean; predicate?: (args: ReadonlyArray<unknown>) => boolean }) => {
  const calls: Array<string> = []
  const gates: Array<() => void> = []
  const reached = latch()
  const state = { decisions: 0, predicate: hold.predicate }
  const runtime = EffectRuntime.make({
    globals: () => ({
      request: EffectHost.fn(
        ([method, url], call) => {
          calls.push(`${String(method)} ${String(url)} ${call.key}`)
          reached.resolve()
          if (!hold.hang) return Effect.succeed(`${String(method)}:${String(url)}`)
          return new Promise<unknown>((resolve) =>
            gates.push(() => resolve(`${String(method)}:${String(url)}`)),
          )
        },
        requestOptions(state),
      ),
    }),
  })
  return {
    runtime,
    calls,
    reached: reached.promise,
    decisions: () => state.decisions,
    release: () => gates.shift()?.(),
  }
}

describe("Promise API", () => {
  test("a GET call is detached and re-run on resume with the same key, and the decision is not made again", async () => {
    const first = promiseCase({ hang: true })
    const program = first.runtime.program('const a = await request("GET", "/a"); return a', { runId: "r" })
    const running = program.run()
    await first.reached
    const suspended = await program.suspend()
    expect(await running).toBe(suspended)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(first.calls).toEqual(["GET /a r:0"])
    expect(first.decisions()).toBe(1)

    // A fresh runtime, whose own predicate would say no, still re-runs the call: the saved call kept the answer.
    const second = promiseCase({})
    const outcome = await second.runtime.resume(toBytes(suspended.state)).run()
    expect(outcome).toMatchObject({ ok: true, value: "GET:/a" })
    expect(second.calls).toEqual(["GET /a r:0"])
    expect(second.decisions()).toBe(0)
  })

  test("a POST call in flight blocks the suspend until it finishes", async () => {
    const post = promiseCase({ hang: true })
    const program = post.runtime.program('return await request("POST", "/a")', { runId: "p" })
    const running = program.run()
    await post.reached
    await expect(program.suspend()).rejects.toMatchObject({ name: "SuspendError" })
    expect(post.decisions()).toBe(1)
    post.release()
    expect(await running).toMatchObject({ ok: true, value: "POST:/a" })
  })

  test("Host.observe keeps the predicate's per-call decision", async () => {
    const observedCase = (hold: { hang?: boolean }) => {
      const calls: Array<string> = []
      const gates: Array<() => void> = []
      const reached = latch()
      const state = { decisions: 0 }
      const runtime = Runtime.make({
        globals: () => ({
          request: Host.observe(
            Host.fn(
              ([method, url], call) => {
                calls.push(`${String(method)} ${String(url)} ${call.key}`)
                reached.resolve()
                if (!hold.hang) return `${String(method)}:${String(url)}`
                return new Promise<unknown>((resolve) =>
                  gates.push(() => resolve(`${String(method)}:${String(url)}`)),
                )
              },
              requestOptions(state),
            ),
            { before: () => {} },
          ),
        }),
      })
      return {
        runtime,
        calls,
        reached: reached.promise,
        decisions: () => state.decisions,
        release: () => gates.shift()?.(),
      }
    }

    const first = observedCase({ hang: true })
    const program = first.runtime.program('const a = await request("GET", "/a"); return a', { runId: "o" })
    const running = program.run()
    await first.reached
    const suspended = await program.suspend()
    expect(await running).toBe(suspended)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(first.calls).toEqual(["GET /a o:0"])
    expect(first.decisions()).toBe(1)

    const second = observedCase({})
    const outcome = await second.runtime.resume(toBytes(suspended.state)).run()
    expect(outcome).toMatchObject({ ok: true, value: "GET:/a" })
    expect(second.calls).toEqual(["GET /a o:0"])
    expect(second.decisions()).toBe(0)

    const post = observedCase({ hang: true })
    const posting = post.runtime.program('return await request("POST", "/a")', { runId: "o-p" })
    const postRun = posting.run()
    await post.reached
    await expect(posting.suspend()).rejects.toMatchObject({ name: "SuspendError" })
    post.release()
    expect(await postRun).toMatchObject({ ok: true, value: "POST:/a" })
  })

  test("a throwing or non-boolean predicate is not idempotent", async () => {
    for (const predicate of [
      () => {
        throw new Error("no decision")
      },
      () => "yes" as unknown as boolean,
    ]) {
      const hold = promiseCase({ hang: true, predicate })
      const program = hold.runtime.program('return await request("GET", "/a")', { runId: "t" })
      const running = program.run()
      await hold.reached
      await expect(program.suspend()).rejects.toMatchObject({ name: "SuspendError" })
      hold.release()
      expect(await running).toMatchObject({ ok: true, value: "GET:/a" })
    }
  })
})

describe("Effect API", () => {
  test("a GET call is detached and re-run on resume with the same key, and the decision is not made again", async () => {
    const first = effectCase({ hang: true })
    const program = first.runtime.program('const a = await request("GET", "/a"); return a', { runId: "r" })
    const fiber = Effect.runFork(program.run())
    await first.reached
    const suspended = await Effect.runPromise(program.suspend())
    expect(await Effect.runPromise(Fiber.join(fiber))).toBe(suspended)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(first.calls).toEqual(["GET /a r:0"])
    expect(first.decisions()).toBe(1)

    const second = effectCase({})
    const outcome = await Effect.runPromise(second.runtime.resume(effectToBytes(suspended.state)).run())
    expect(outcome).toMatchObject({ ok: true, value: "GET:/a" })
    expect(second.calls).toEqual(["GET /a r:0"])
    expect(second.decisions()).toBe(0)
  })

  test("a POST call in flight blocks the suspend until it finishes", async () => {
    const post = effectCase({ hang: true })
    const program = post.runtime.program('return await request("POST", "/a")', { runId: "p" })
    const fiber = Effect.runFork(program.run())
    await post.reached
    const error = await Effect.runPromise(Effect.flip(program.suspend()))
    expect(error).toMatchObject({ name: "SuspendError" })
    expect(post.decisions()).toBe(1)
    post.release()
    expect(await Effect.runPromise(Fiber.join(fiber))).toMatchObject({ ok: true, value: "POST:/a" })
  })

  test("a throwing or non-boolean predicate is not idempotent", async () => {
    for (const predicate of [
      () => {
        throw new Error("no decision")
      },
      () => "yes" as unknown as boolean,
    ]) {
      const hold = effectCase({ hang: true, predicate })
      const program = hold.runtime.program('return await request("GET", "/a")', { runId: "t" })
      const fiber = Effect.runFork(program.run())
      await hold.reached
      const error = await Effect.runPromise(Effect.flip(program.suspend()))
      expect(error).toMatchObject({ name: "SuspendError" })
      hold.release()
      expect(await Effect.runPromise(Fiber.join(fiber))).toMatchObject({ ok: true, value: "GET:/a" })
    }
  })
})
