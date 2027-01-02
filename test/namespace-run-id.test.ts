import { expect, test } from "bun:test"
import { Effect } from "effect"
import { Host as EffectHost, Runtime as EffectRuntime } from "../src/effect/index.js"
import { Host, Runtime, toBytes } from "../src/index.js"

test("concurrent cells pass their own runId to Namespace keys/resolve and keep run.id across mid-slice interleave", async () => {
  const bStarted = Promise.withResolvers<void>()
  const bStartGate = Promise.withResolvers<string>()
  const bWaitGate = Promise.withResolvers<string>()
  let bWaited = false
  let bWaitRunId = ""
  const observed: Array<string> = []

  const rt = Runtime.make({
    limits: { timeoutMs: 5_000 },
    globals: (run) => ({
      who: Host.fn(() => run.id),
      releaseB: Host.fn(() => bStartGate.resolve("ticket-b")),
      isBWaited: Host.fn(() => bWaited),
      tools: Host.observe(
        Host.namespace({
          keys: (_path, runId) => [`k:${runId}`],
          resolve: (path, runId) => {
            if (path[0] === "ping") return Host.fn(() => `pong:${runId}`)
            if (path[0] === "job") {
              return Host.durableFn<string>({
                start: () => {
                  bStarted.resolve()
                  return bStartGate.promise
                },
                wait: (data) => {
                  bWaitRunId = run.id
                  bWaited = true
                  return bWaitGate.promise.then((v) => `${data}:${v}:${runId}`)
                },
                cancel: () => {},
              })
            }
            return Host.missing(`missing ${path.join(".")}`)
          },
        }),
        { before: (call) => void observed.push(call.key) },
      ),
    }),
  })

  const session = rt.experimental.session({ runId: "base" })
  const cellB = session.eval("return await tools.job()", { runId: "run-B" })
  await bStarted.promise

  // Cell A resolves B's durable start and spins across a slice yield so B enters wait() while A is active.
  const cellA = session.eval(
    `
    releaseB();
    while (!isBWaited()) {}
    const loop = [];
    for (const k in tools) loop.push(k);
    return {
      who: who(),
      keys: Object.keys(tools),
      own: Object.getOwnPropertyNames(tools),
      loop,
      ping: tools.ping(),
    };
    `,
    { runId: "run-A" },
  )

  expect(await cellA).toMatchObject({
    ok: true,
    value: { who: "run-A", keys: ["k:run-A"], own: ["k:run-A"], loop: ["k:run-A"], ping: "pong:run-A" },
  })
  expect(bWaitRunId).toBe("run-B")
  bWaitGate.resolve("ok")
  expect(await cellB).toMatchObject({ ok: true, value: "ticket-b:ok:run-B" })
  expect(observed).toHaveLength(2)
  expect(observed[0]).toBe("run-B:0")
  expect(observed[1]).toMatch(/^run-A:\d+$/)
})

test("Effect Host.namespace and Host.observe forward per-cell runId", async () => {
  const gate = Promise.withResolvers<void>()
  const arrived = Promise.withResolvers<void>()
  const seen: Array<string> = []
  const rt = EffectRuntime.make({
    globals: () => ({
      tools: EffectHost.observe(
        EffectHost.namespace({
          keys: (_path, runId) => [runId],
          resolve: (path, runId) =>
            path[0] === "wait"
              ? EffectHost.fn(
                  () =>
                    Effect.promise(async () => {
                      arrived.resolve()
                      await gate.promise
                      return runId
                    }),
                  { type: "async" },
                )
              : EffectHost.fn(() => Effect.succeed(runId)),
        }),
        { before: (call) => Effect.sync(() => void seen.push(call.key)) },
      ),
    }),
  })
  const session = rt.experimental.session({ runId: "base" })
  const a = Effect.runPromise(session.eval("const w = await tools.wait(); return [w, Object.keys(tools)[0]]", { runId: "eff-A" }))
  await arrived.promise
  const b = await Effect.runPromise(session.eval("return [tools.id(), Object.keys(tools)[0]]", { runId: "eff-B" }))
  gate.resolve()
  expect(b).toMatchObject({ ok: true, value: ["eff-B", "eff-B"] })
  expect(await a).toMatchObject({ ok: true, value: ["eff-A", "eff-A"] })
  expect(seen).toEqual(["eff-A:0", "eff-B:0"])
})

test("concurrent cells resolve DurableFn and idempotent Fn at the same path", async () => {
  const aStarted = Promise.withResolvers<void>()
  const bStarted = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  let bCalls = 0
  const makeRt = (resumed: boolean) =>
    Runtime.make({
      globals: () => ({
        tools: Host.namespace({
          keys: () => ["op"],
          resolve: (_path, runId) =>
            runId === "run-A"
              ? Host.durableFn<string>({
                  start: () => {
                    aStarted.resolve()
                    return "dur"
                  },
                  wait: async (d) => {
                    if (!resumed) await release.promise
                    return `${d}:${runId}`
                  },
                  cancel: () => {},
                })
              : Host.fn(
                  async () => {
                    bCalls++
                    bStarted.resolve()
                    if (!resumed) await release.promise
                    return undefined
                  },
                  { type: "async", idempotent: true },
                ),
        }),
      }),
    })

  const s1 = makeRt(false).experimental.session({ runId: "base" })
  const pA = s1.program("return await tools.op()", { runId: "run-A" }).run()
  const pB = s1.program("return (await tools.op()) === undefined", { runId: "run-B" }).run()
  await Promise.all([aStarted.promise, bStarted.promise])
  // Succeeds only because run-B's plain Fn preserved idempotent: true alongside run-A's DurableFn.
  const suspended = await s1.suspend()
  await Promise.all([pA, pB])

  const { programs } = makeRt(true).experimental.resume(toBytes(suspended.state))
  const byId = new Map(programs.map((p) => [p.runId, p.program]))
  const [resA, resB] = await Promise.all([byId.get("run-A")!.run(), byId.get("run-B")!.run()])
  expect(resA).toMatchObject({ ok: true, value: "dur:run-A" })
  expect(resB).toMatchObject({ ok: true, value: true })
  expect(bCalls).toBe(2)
})

test("restored durable call passes call runId and driver.wait fails loudly when missing or non-durable", async () => {
  const started = Promise.withResolvers<void>()
  const hold = Promise.withResolvers<string>()
  const rt1 = Runtime.make({
    globals: () => ({
      tools: Host.namespace({
        keys: () => ["job"],
        resolve: () =>
          Host.durableFn<string>({
            start: () => (started.resolve(), "t"),
            wait: () => hold.promise,
            cancel: () => {},
          }),
      }),
    }),
  })
  const s1 = rt1.experimental.session({ runId: "base" })
  const running = s1.program("return await tools.job()", { runId: "cell-1" }).run()
  await started.promise
  const bytes = toBytes((await s1.suspend()).state)
  await running

  for (const mode of ["missing", "plain"] as const) {
    const seen: Array<string> = []
    let calls = 0
    const rt2 = Runtime.make({
      limits: { timeoutMs: 2_000 },
      globals: () => ({
        tools: Host.namespace({
          keys: () => ["job"],
          resolve: (_path, runId) => {
            seen.push(runId)
            // First lookup is checkDurableCalls during resume(); second is driver.wait().
            if (calls++ === 0) return Host.durableFn<string>({ start: () => "t", wait: () => "ok", cancel: () => {} })
            return mode === "missing" ? Host.missing("gone") : Host.fn(() => "plain")
          },
        }),
      }),
    })
    const { program } = rt2.experimental.resume(bytes)
    const outcome = await program.run()
    expect(seen).toEqual(["cell-1", "cell-1"])
    expect(outcome).toMatchObject({
      ok: false,
      error: {
        kind: "ExecutionFailure",
        message: expect.stringContaining(
          mode === "missing"
            ? "tools.job is not available in this runtime."
            : "tools.job is no longer a durable function in this runtime.",
        ),
      },
    })
  }
})
