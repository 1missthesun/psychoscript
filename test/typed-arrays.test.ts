import { describe, expect, test } from "bun:test"
import { Host, Runtime, SnapshotError, toBytes } from "../src/index.js"
import { runProgram } from "./run.js"

const value = async (code: string, globals: Runtime.Globals = {}) => {
  const result = await Runtime.make({ globals: () => globals }).execute(code)
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return result.value
}

// The program's result, and what Bun gives for the same code.
const both = async (code: string) => [await value(code), new Function(code)()]

const kinds = `[Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array,
  Float16Array, Float32Array, Float64Array]`

describe("typed arrays", () => {
  test("every kind converts and stores its elements as the host does", async () => {
    const [program, host] = await both(`return ${kinds}.map((Kind) => {
      const a = new Kind([1.5, -1.5, 300, -129, 70000, 2 ** 32 + 5, NaN, Infinity, "12", true, null])
      a[0] = -0.5
      a[20] = 1
      return [Kind.name, Kind.BYTES_PER_ELEMENT, a.BYTES_PER_ELEMENT, a.length, a.byteLength, String(a),
        Object.prototype.toString.call(a), String(new Kind(3)), String(new Kind(new Float64Array([1.9, -7]))),
        String(Kind.from(new Set([1, 2]), (x) => x * 3)), String(Kind.of(4, 5)), Object.keys(a).length]
    })`)
    expect(program).toEqual(host)
  })

  test("every kind has the methods, as the host's do", async () => {
    const [program, host] = await both(`return ${kinds}.map((Kind) => {
        const a = new Kind([5, 1, 4, 2, 3])
        return [a.at(-1), String(a.slice(1, 3)), String(a.toSorted()), String(a.toReversed()),
          String(a.with(0, 9)), String(a.toSorted((x, y) => y - x)), a.indexOf(4), a.lastIndexOf(4, -3),
          a.includes(2), a.join("-"), String(a.map((x) => x * 2)), String(a.filter((x) => x > 2)),
          a.reduce((s, x) => s + x), a.findLast((x) => x < 3), [...a.entries()].join(";"),
          String(new Kind(a.buffer, Kind.BYTES_PER_ELEMENT, 2)), String(a.fill(7, 1, -1)),
          String(a.copyWithin(0, 3)), String(a.sort()), String(a.reverse()), String(a.subarray(-2))]
      })`)
    expect(program).toEqual(host)
  })

  test("views over one buffer see each other's writes", async () => {
    const [program, host] = await both(`const buffer = new ArrayBuffer(16)
      const ints = new Int32Array(buffer)
      const bytes = new Uint8Array(buffer, 4, 8)
      const floats = new Float64Array(buffer, 8, 1)
      const view = new DataView(buffer)
      const tail = ints.subarray(2)
      ints[1] = -2
      bytes[4] = 0xff
      floats[0] = 1.5
      view.setInt16(2, 0x1234, true)
      tail.set([7], 1)
      ints.set(ints.subarray(0, 2), 1)
      return [String(ints), String(bytes), floats[0], tail.buffer === buffer, floats.buffer === ints.buffer,
        tail.byteOffset, String(new Uint16Array(buffer, 2, 1))]`)
    expect(program).toEqual(host)
  })

  test("BigInt64Array and BigUint64Array hold BigInts", async () => {
    const [program, host] = await both(`const a = new BigInt64Array([1n, -2n])
      const b = new BigUint64Array(a.buffer)
      a[0] = 2n ** 63n
      return [String(a), String(b), String(a.map((x) => x * 3n)), String(BigInt64Array.from(["5", true])),
        a.includes(-2n), a.includes(-2), String(new BigUint64Array(2).fill(-1n)), String(b.toSorted())]`)
    expect(program).toEqual(host)
  })

  test("with and copyWithin convert their arguments through program methods, in order", async () => {
    const [program, host] = await both(`const seen = []
      const n = (value) => ({ valueOf: () => (seen.push(value), value) })
      const a = new Int16Array([1, 2, 3, 4])
      return [String(a.with(n(0), n(5))), String(a.copyWithin(n(0), n(2), n(3))), seen]`)
    expect(program).toEqual(host)
  })

  test("throw the errors buffer views throw in V8, and the Uint8Array ones under their own name", async () => {
    const messages =
      await value(`return [() => new Int32Array(new ArrayBuffer(5)), () => new Int32Array(new ArrayBuffer(8), 1),
      () => new Int32Array(new ArrayBuffer(8), 0, 3), () => new Int8Array(-1), () => Int8Array(2),
      () => new BigInt64Array(new Int8Array(1)), () => new Int8Array(new BigInt64Array(1)), () => new Int8Array(2).with(5, 1),
      () => new Int8Array(2).set([1, 2, 3]), () => new Int8Array(2).set([1], -1),
      () => Int8Array.prototype.at.call([], 0), () => Int8Array.prototype.sort.call([])]
      .map((f) => { try { f() } catch (e) { return e.name + ": " + e.message } })`)
    expect(messages).toEqual([
      "RangeError: byte length of Int32Array should be a multiple of 4",
      "RangeError: start offset of Int32Array should be a multiple of 4",
      "RangeError: Invalid typed array length: 3",
      "RangeError: Invalid typed array length: -1",
      "TypeError: Constructor Int8Array requires 'new'.",
      "TypeError: Cannot mix BigInt and other types, use explicit conversions",
      "TypeError: Cannot mix BigInt and other types, use explicit conversions",
      "RangeError: Invalid typed array index",
      "RangeError: Int8Array.set: the source does not fit at that offset.",
      "RangeError: Int8Array.set: the source does not fit at that offset.",
      "TypeError: Int8Array.prototype.at called on incompatible receiver an array.",
      "TypeError: %TypedArray%.prototype.sort called on incompatible receiver an array.",
    ])
  })

  test("allocations are capped and long work stays within the timeout", async () => {
    const run = (code: string) => Runtime.make({ limits: { timeoutMs: 500 } }).execute(code)
    expect(await run(`new Float64Array(1_250_001)`)).toMatchObject({ ok: false })
    expect(await run(`new Float64Array(new Int8Array(2_000_000))`)).toMatchObject({ ok: false })
    expect(await run(`return new Float64Array(1_250_000).length`)).toMatchObject({ ok: true, value: 1_250_000 })
    const started = performance.now()
    expect(await run(`while (true) new Int32Array(2_500_000).fill(1).sort().reverse().map((x) => x)`)).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("timed out") },
    })
    expect(performance.now() - started).toBeLessThan(2000)
  })

  test("refuse text past the string limit before building it", async () => {
    const run = (code: string) => Runtime.make({ limits: { timeoutMs: 200 } }).execute(code)
    for (const code of [
      `new Int8Array(10_000_000).join("x".repeat(1000))`,
      `new Int8Array(10_000_000).join("x".repeat(2))`,
      `new Int8Array(10_000_000).fill(-100).toString()`,
      `String(new BigInt64Array(1_250_000).fill(-(2n ** 62n)))`,
      `console.log(new Int8Array(10_000_000).fill(-100))`,
    ]) {
      const started = performance.now()
      expect(await run(code)).toMatchObject({
        ok: false,
        error: { message: expect.stringContaining("Invalid string length") },
      })
      expect(performance.now() - started).toBeLessThan(1000)
    }
    expect(await run(`return new Int8Array([1, -2]).join("--") + String(new Float32Array([0.5]))`)).toMatchObject({
      value: "1---20.5",
    })
    const logged = await Runtime.make().execute(
      `console.log(new BigInt64Array([1n, -2n])); console.log(new Float32Array(0)); console.log(new Uint8Array(2))`,
    )
    expect(logged.logs).toEqual(["BigInt64Array(2) [1n,-2n]", "Float32Array(0) []", "Uint8Array(2) [0,0]"])
  })

  test("Buffer.copyBytesFrom copies the bytes of any kind", async () => {
    const [program, host] = await both(`return [[...Buffer.copyBytesFrom(new Int16Array([0x0102, 0x0304]))],
      [...Buffer.copyBytesFrom(new Float32Array([1, 2]), 1)], [...Buffer.copyBytesFrom(new BigInt64Array([5n, 6n]), 1, 1)],
      Buffer.isBuffer(Buffer.copyBytesFrom(new Uint8ClampedArray([1])))]`)
    expect(program).toEqual(host)
    expect(program).toEqual([[2, 1, 4, 3], [0, 0, 0, 64], [6, 0, 0, 0, 0, 0, 0, 0], true])
  })

  test("cross to and from host functions as copies of their kind, and never as the result", async () => {
    const seen: Array<unknown> = []
    const take = Host.fn(([data]) => {
      seen.push(data)
      return new Float64Array([0.5, 2])
    })
    expect(
      await value(`const back = take(new Uint16Array([1, 258]).subarray(1)); take(new Float32Array(1))
        return [back instanceof Float64Array, String(back), back.byteLength]`, { take }),
    ).toEqual([true, "0.5,2", 16])
    expect(seen).toEqual([new Uint16Array([258]), new Float32Array(1)])
    const result = await Runtime.make().execute(`return new Int8Array(1)`)
    expect(result).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("An Int8Array cannot cross") },
    })
  })
})

describe("typed array snapshots", () => {
  test("keep kinds and the views sharing a buffer", () => {
    const code = `
      const ints = new Int32Array(4)
      const bytes = new Uint8Array(ints.buffer, 4, 4)
      const tail = ints.subarray(2)
      const big = new BigInt64Array(ints.buffer, 8, 1)
      const view = new DataView(ints.buffer)
      for (let i = 0; i < 3; i++) await null
      bytes[0] = 1
      tail[1] = -1
      for (let i = 0; i < 3; i++) await null
      return [String(ints), tail.buffer === ints.buffer, String(big), view.getInt8(15), Object.prototype.toString.call(tail),
        String(new Float32Array([1.5]).map((x) => x * 2))]`
    const straight = runProgram(code)
    expect(straight).toMatchObject({
      ok: true,
      value: ["0,1,0,-1", true, "-4294967296", -1, "[object Int32Array]", "3"],
    })
    let trips = 0
    expect(runProgram(code, { roundTrip: { every: 1, max: 1000 }, onTrip: () => trips++ })).toEqual(straight)
    expect(trips).toBeGreaterThan(10)
  })

  test("refuse forged typed arrays", async () => {
    const make = (hang: boolean) =>
      Runtime.make({
        globals: () => ({
          wait: Host.fn(() => (hang ? new Promise(() => {}) : null), { type: "async", idempotent: true }),
        }),
      })
    const program = make(true).program(
      `const ints = new Int32Array(new ArrayBuffer(8), 4)
       const bytes = new Uint8Array(ints.buffer)
       const other = new ArrayBuffer(8)
       const fresh = new Int16Array(2)
       const twin = new Int16Array(2)
       await wait()
       return [ints[0], bytes.length, other.byteLength, fresh.buffer.byteLength, twin.length]`,
      { runId: "r" },
    )
    const running = program.run()
    await Bun.sleep(5)
    const suspended = await program.suspend()
    await running
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    type Saved = { records: Array<{ t: string; o?: number; f?: Array<unknown>; p?: unknown }> }
    const resume = async (change: (saved: Saved) => void) => {
      const saved = JSON.parse(new TextDecoder().decode(toBytes(suspended.state))) as Saved
      change(saved)
      return make(false)
        .resume(new TextEncoder().encode(JSON.stringify(saved)))
        .run()
        .catch((caught: unknown) => caught)
    }
    const record = (saved: Saved, type: string) => saved.records.find((item) => item.t === type)!
    expect(await resume(() => {})).toMatchObject({ ok: true, value: [0, 8, 8, 4, 2] })
    const refused = async (change: (saved: Saved) => void, reason: string) => {
      const outcome = await resume(change)
      expect(outcome).toBeInstanceOf(SnapshotError)
      expect((outcome as Error).message).toContain(reason)
    }
    // An Int32Array's memory restored as an Int16Array, under Int32Array.prototype.
    await refused((saved) => (record(saved, "Int32Array").t = "Int16Array"), "prototype is not its kind's")
    // Without their buffer: part of one, and all of one an ArrayBuffer object holds.
    await refused((saved) => (record(saved, "TypedArrayObj").f![1] = ["u"]), "views part of one")
    await refused((saved) => (record(saved, "Bytes").f![1] = ["u"]), "hold the same memory")
    // Two typed arrays holding the same memory as their own.
    await refused((saved) => {
      const [fresh, twin] = saved.records.filter((item) => JSON.stringify(item.p) === '["i","Int16Array.prototype"]')
      twin!.f = [...fresh!.f!]
    }, "hold the same memory")
    // Misaligned, and past the end of the buffer.
    expect(await resume((saved) => (record(saved, "Int32Array").o = 2))).toBeInstanceOf(SnapshotError)
    expect(await resume((saved) => (record(saved, "Int32Array").o = 8))).toBeInstanceOf(SnapshotError)
    // A Uint8Array holding an Int32Array, and a typed array whose buffer is another one.
    expect(
      await resume((saved) => {
        record(saved, "Bytes").f![0] = record(saved, "TypedArrayObj").f![0]
      }),
    ).toBeInstanceOf(SnapshotError)
    expect(
      await resume((saved) => {
        const buffers = saved.records
          .filter((item) => item.t === "ArrayBufferObj")
          .map((item) => saved.records.indexOf(item))
        const ints = record(saved, "TypedArrayObj")
        const own = (ints.f![1] as [string, number])[1]
        ints.f![1] = ["r", buffers.find((at) => at !== own)!]
      }),
    ).toBeInstanceOf(SnapshotError)
  })
})

describe("typed array cross-kind search and offset validation", () => {
  test("cross-kind .call on includes, indexOf, and lastIndexOf uses the receiver's kind", async () => {
    const [program, host] = await both(`
      const bi = new BigInt64Array([1n, -1n, 2n, -1n])
      const i8 = new Int8Array([1, -1, 2, -1])
      return [
        Int8Array.prototype.includes.call(bi, 1n),
        Int8Array.prototype.indexOf.call(bi, 1n),
        Int8Array.prototype.lastIndexOf.call(bi, -1n),
        Int8Array.prototype.includes.call(bi, 1),
        BigInt64Array.prototype.includes.call(i8, 1),
        BigInt64Array.prototype.indexOf.call(i8, -1),
        BigInt64Array.prototype.lastIndexOf.call(i8, -1),
        BigInt64Array.prototype.includes.call(i8, 1n),
        BigUint64Array.prototype.includes.call(bi, -1n),
        BigUint64Array.prototype.indexOf.call(bi, -1n),
        BigUint64Array.prototype.lastIndexOf.call(bi, -1n),
      ]`)
    expect(program).toEqual(host)
    expect(program).toEqual([true, 0, 3, false, true, 1, 3, false, true, 1, 3])
    expect(
      await value(`
        const bu = new BigUint64Array([0n, 1n])
        return [
          BigInt64Array.prototype.includes.call(bu, 2n ** 64n),
          BigInt64Array.prototype.indexOf.call(bu, 2n ** 64n),
        ]
      `),
    ).toEqual([false, -1])
  })

  test("non-finite and negative buffer offsets report out-of-bounds instead of alignment errors", async () => {
    const messages = await value(`return [
      () => new Uint8Array(new ArrayBuffer(8), Infinity),
      () => new Int32Array(new ArrayBuffer(8), Infinity),
      () => new Uint8Array(new ArrayBuffer(8), -Infinity),
      () => new Int32Array(new ArrayBuffer(8), -4),
    ].map((f) => { try { f() } catch (e) { return e.name + ": " + e.message } })`)
    expect(messages).toEqual([
      "RangeError: Start offset Infinity is outside the bounds of the buffer",
      "RangeError: Start offset Infinity is outside the bounds of the buffer",
      "RangeError: Start offset -Infinity is outside the bounds of the buffer",
      "RangeError: Start offset -4 is outside the bounds of the buffer",
    ])
  })
})

describe("typed arrays in persistent sessions and built-in reuse", () => {
  const makeStore = () => {
    const blobs = new Map<string, Uint8Array>()
    let next = 0
    return {
      blobs,
      store: {
        put: (bytes: Uint8Array) => {
          const key = `blob-${++next}`
          blobs.set(key, new Uint8Array(bytes))
          return key
        },
        get: (key: string) => {
          const bytes = blobs.get(key)
          if (bytes === undefined) throw new Error(`missing blob ${key}`)
          return new Uint8Array(bytes)
        },
      },
    }
  }

  const evalOk = async (session: Runtime.Session, code: string) => {
    const result = await session.eval(code)
    if (!result.ok) throw new Error(`${result.error.kind}: ${result.error.message}`)
    return result.value
  }

  test("typed arrays and shared buffer views survive session save/restore and mid-cell suspend/resume", async () => {
    const runtime = Runtime.make()
    const session = runtime.experimental.session()
    await evalOk(
      session,
      `
      const ab = new ArrayBuffer(16)
      const u32 = new Uint32Array(ab)
      const i32 = new Int32Array(ab)
      const f64 = new Float64Array(ab, 8, 1)
      const bi = new BigInt64Array([10n, -20n])
      u32[0] = 0xdeadbeef
      f64[0] = 3.25
    `,
    )
    const restored = runtime.experimental.restore(toBytes(session.save()))
    expect(
      await evalOk(
        restored,
        `
        i32[1] = -7
        return [u32[0], u32[1], i32[1], f64[0], u32.buffer === i32.buffer, f64.buffer === ab, String(bi)]
      `,
      ),
    ).toEqual([0xdeadbeef, 0xfffffff9, -7, 3.25, true, true, "10,-20"])

    const arrived = Promise.withResolvers<void>()
    const makeWaitRuntime = (hang: boolean) =>
      Runtime.make({
        globals: () => ({
          wait: Host.fn(
            () => {
              if (!hang) return 42
              arrived.resolve()
              return new Promise(() => {})
            },
            { type: "async", idempotent: true },
          ),
        }),
      })
    const live = makeWaitRuntime(true).experimental.session()
    await evalOk(live, `const buf = new ArrayBuffer(16); const ints = new Int32Array(buf); const dbl = new Float64Array(buf, 8, 1)`)
    const prog = live.program(`ints[0] = 9; const v = await wait(); dbl[0] = v + 0.5; return [ints[0], dbl[0], ints.buffer === dbl.buffer]`)
    const running = prog.run()
    await arrived.promise
    const suspended = await live.suspend()
    await running
    const resumed = makeWaitRuntime(false).experimental.resume(toBytes(suspended.state))
    expect(await resumed.program.run()).toMatchObject({ ok: true, value: [9, 42.5, true] })
  })

  test("session unload and trim trace shared typed-array buffers and accurately measure byte size", async () => {
    const { store } = makeStore()
    const runtime = Runtime.make()
    const session = runtime.experimental.session({ store })
    await evalOk(
      session,
      `
      const sharedI32 = new Int32Array(4)
      const sharedF64 = new Float64Array(sharedI32.buffer, 8, 1)
      sharedI32[0] = 123
      sharedF64[0] = 6.5
      const bigU32 = new Uint32Array(4096)
      bigU32[4095] = 777
      const bigF64 = new Float64Array(2048)
      bigF64[2047] = -12.25
      const smallI32 = new Int32Array([1, 2, 3, 4])
    `,
    )

    // Unloading only one view of a shared ArrayBuffer must skip it while the sibling stays resident.
    const partial = await session.unload(["sharedI32"])
    expect(partial.unloaded).toEqual([])
    expect(partial.skipped).toEqual(["sharedI32"])

    // Unloading both views writes one shared island blob; faulting them back preserves shared memory.
    const bothViews = await session.unload(["sharedI32", "sharedF64"])
    expect(bothViews.skipped).toEqual([])
    expect(bothViews.keys).toHaveLength(1)
    expect(
      await evalOk(
        session,
        `
        sharedI32[1] = 456
        return [sharedI32[0], sharedI32[1], sharedF64[0], sharedI32.buffer === sharedF64.buffer]
      `,
      ),
    ).toEqual([123, 456, 6.5, true])

    // Advance one cell without touching bigU32 / bigF64 / smallI32 so trim() can measure and unload the big ones.
    await evalOk(session, "1 + 1")
    const trimmed = await session.trim({ idleCells: 1, minBytes: 10_000 })
    const trimmedNames = trimmed.unloaded.flatMap((group) => group.names).sort()
    expect(trimmedNames).toEqual(["bigF64", "bigU32"])
    // smallI32 (~16 bytes) stays loaded while bigU32 and bigF64 are unloaded.
    const byName = new Map(session.bindings().map((b) => [b.name, b]))
    expect(byName.get("smallI32")?.loaded).toBe(true)
    expect(byName.get("bigU32")?.loaded).toBe(false)
    expect(byName.get("bigF64")?.loaded).toBe(false)
    // Faulting them back after restore returns the exact contents.
    const restored = runtime.experimental.restore(toBytes(session.save()), { store })
    expect(await evalOk(restored, "return [bigU32[4095], bigF64[2047], smallI32[3]]")).toEqual([777, -12.25, 4])
  })

  test("mutating Int32Array.prototype in a failing run does not leak to the next run", async () => {
    const rt = Runtime.make({ reuse: true })
    // Warm up the idle pool with a clean run.
    expect(await rt.execute("return new Int32Array([1, 2])[1]")).toMatchObject({ ok: true, value: 2 })
    // Mutate Int32Array.prototype and throw.
    const failed = await rt.execute(`
      Int32Array.prototype.leaked = 99
      Int32Array.prototype.at = () => -1
      throw new Error("boom")
    `)
    expect(failed.ok).toBe(false)
    // The next run must see a pristine Int32Array.prototype.
    expect(
      await rt.execute(`
        const a = new Int32Array([10, 20])
        return [typeof Int32Array.prototype.leaked, "leaked" in a, a.at(1)]
      `),
    ).toMatchObject({ ok: true, value: ["undefined", false, 20] })
    // A clean failing run that only reads/constructs typed arrays also leaves the next run clean.
    const cleanFail = await rt.execute("const a = new Float64Array([1.5]); throw new RangeError(String(a[0]))")
    expect(cleanFail.ok).toBe(false)
    expect(await rt.execute("return new Float64Array([2.5]).at(0)")).toMatchObject({ ok: true, value: 2.5 })
  })
})
