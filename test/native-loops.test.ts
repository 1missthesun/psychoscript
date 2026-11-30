import { describe, expect, test } from "bun:test"
import { Host, Runtime, SnapshotError, toBytes } from "../src/index.js"
import { createBuiltins } from "../src/runtime/intrinsics.js"
import { Interpreter } from "../src/runtime/interpreter.js"
import { parseVmSource } from "./run.js"

// The native callback loops (Op.EACH behind map, filter, forEach, reduce, some, every, the find methods, flatMap,
// Array.from of an array, Map and Set forEach, and sort's merges) keep the security model: program code runs only as VM
// frames, host functions only through host calls, and a restored loop's state is checked.

const wait = (ms: number) => new Promise((done) => setTimeout(done, ms))

const globals = () => ({
  bump: Host.fn(([value]) => {
    if (typeof value !== "object" || value === null) return (value as number) * 2
    ;(value as { k: number }).k = 99
    return (value as { k: number }).k
  }),
  compare: Host.fn(([a, b]) => (a as number) - (b as number)),
  later: Host.fn(async ([value]) => (await wait(20), value as number) * 3, { type: "async", idempotent: true }),
  thenable: Host.fn(async ([a, b]) => (a as number) - (b as number)),
  durable: Host.durableFn({
    start: ([value]) => ({ value: value as number }),
    wait: async (data) => (await wait(20), data.value * 10),
    cancel: () => {},
  }),
})
const runtime = Runtime.make({ globals })
const value = async (code: string) => {
  const result = await runtime.execute(code)
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return result.value
}
const error = async (code: string, options?: Parameters<typeof Runtime.make>[0]) => {
  const result = await (options ? Runtime.make(options) : runtime).execute(code)
  if (result.ok) throw new Error(`expected failure, got ${JSON.stringify(result.value)}`)
  return result.error
}

describe("program code runs only in the VM", () => {
  test("accessor elements are refused before any loop sees them", async () => {
    const message = "Accessor properties are not supported on array elements"
    expect((await error("const a = [1, 2]; Object.defineProperty(a, 1, { get() { return 5 } }); return a.map((x) => x)")).message).toContain(message)
    expect((await error("[1, 2, 3].map((x, i, a) => { if (i === 0) Object.defineProperty(a, 2, { get() { return 5 } }); return x })")).message).toContain(message)
  })

  test("a comparator's object result converts in the VM", async () => {
    expect(await value("return [3, 1, 2].sort((a, b) => ({ valueOf() { return a - b } }))")).toEqual([1, 2, 3])
    expect(await value("return [3, 1, 2].sort((a, b) => ({ [Symbol.toPrimitive]() { return b - a } }))")).toEqual([3, 2, 1])
    expect(await value("return [2, 1, 3].sort(() => '1')")).toEqual([3, 1, 2])
    expect(await value("try { [2, 1].sort(() => ({ valueOf() { throw new RangeError('no') } })) } catch (e) { return [e.name, e.message] }")).toEqual(["RangeError", "no"])
    expect(await value("try { [2, 1].sort(() => 1n) } catch (e) { return e.name }")).toBe("TypeError")
    expect((await error("[2, 1].sort(() => Promise.resolve(1))")).message).toContain("Unary operators require data values")
  })

  test("a callback's throw reaches the program's catch", async () => {
    expect(await value("try { [1, 2].filter((x) => { throw new TypeError('t' + x) }) } catch (e) { return [e.name, e.message] }")).toEqual(["TypeError", "t1"])
    expect(await value("try { [3, 1, 2].sort(() => { throw 7 }) } catch (e) { return e }")).toBe(7)
  })

  test("a callback, a comparator's valueOf, or a long hole run that runs on is stopped by the timeout", async () => {
    const limited = { limits: { timeoutMs: 50 } }
    for (const code of [
      "[1, 2].map(() => { for (;;) {} })",
      "[3, 1, 2].sort(() => ({ valueOf() { for (;;) {} } }))",
      "for (;;) new Array(9_000_000).filter(() => true)",
    ]) {
      const started = performance.now()
      expect((await error(code, limited)).kind).toBe("TimeoutExceeded")
      expect(performance.now() - started).toBeLessThan(1000)
    }
  })
})

describe("the newer loops keep JS semantics", () => {
  test("some and every stop at their answer, and skip holes", async () => {
    expect(await value("return [[1, 2, 3].some((x) => x > 2), [1, 2, 3].every((x) => x > 0), [].some(() => true), [].every(() => false), [, 1].every((x) => x === 1)]")).toEqual([true, true, false, true, true])
    expect(await value("const seen = []; [1, 2, 3].some((x, i, a) => { seen.push(x); if (i === 0) a.push(9); return x === 2 }); return seen")).toEqual([1, 2])
  })

  test("the find methods visit holes, read live, and stop at the fixed length", async () => {
    expect(await value("const seen = []; [0, , 2].find((x, i) => { seen.push([x, i]) }); [0, , 2].findLast((x, i) => { seen.push([x, i]) }); return seen")).toEqual([[0, 0], [null, 1], [2, 2], [2, 2], [null, 1], [0, 0]])
    expect(await value("return [[1, 2, 3].findIndex((x) => x > 1), [1, 2, 3].findLastIndex((x) => x < 3), [1].findIndex(() => false), [1].find(() => false) === undefined]")).toEqual([1, 1, -1, true])
    expect(await value("Array.prototype[1] = 'p'; const r = [0, , 2].find((x, i) => i === 1); delete Array.prototype[1]; return r")).toBe("p")
    expect(await value("return [1, 2, 3].find((x, i, a) => { a.length = 1; return i === 2 })")).toBe(null)
  })

  test("Uint8Array methods loop natively too", async () => {
    expect(await value("const b = new Uint8Array([5, 1, 4]); return [Array.from(b.map((x, i, a) => x + i + a.length)), Array.from(b.filter((x) => x > 1)), b.reduceRight((s, x) => s + x, ''), b.some((x) => x === 4), b.findLastIndex((x) => x > 4)]")).toEqual([[8, 5, 9], [5, 4], "415", true, 0])
  })

  test("flatMap flattens one level, skipping an inner array's holes", async () => {
    expect(await value("return [[1, [2, [3]]].flatMap((x) => x), [1, 2].flatMap((x) => [x, x * 10]), [1, 2].flatMap((x) => [, x]), [1].flatMap(() => 'ab')]")).toEqual([[1, 2, [3]], [1, 10, 2, 20], [1, 2], ["ab"]])
  })

  test("flatMap copies a big array result in bounded steps, and caps only what it appends", async () => {
    // A copy is a step per few thousand elements, so a run slices (and can time out) in the middle of one.
    const vm = new Interpreter<never>({ builtins: createBuiltins() }).vm
    const parsed = parseVmSource("const big = new Array(1_000_000).fill(1); return [1].flatMap(() => big).length")
    if (!parsed.ok) throw new Error(parsed.error.message)
    vm.start(parsed.source)
    vm.tripEvery = 1000
    let slices = 0
    for (let stop = vm.run(); stop.kind !== "done"; stop = vm.run()) slices++
    expect(slices).toBeGreaterThan(100)
    expect(await value("return [1, 2].flatMap((x, i) => (i === 0 ? [10] : new Array(10_000_000)))")).toEqual([10])
  }, 30_000)

  // Round-trip mode saves the 10M-element array at every slice, which takes longer than the timeout measures.
  test.skipIf(process.env.PSYCHOSCRIPT_ROUNDTRIP === "1")("a big flatMap stops at the timeout", async () => {
    const timed = await Runtime.make({ limits: { timeoutMs: 50 } }).execute("const big = new Array(10_000_000).fill(1); for (;;) [1].flatMap(() => big)")
    expect(timed).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  })

  test("Array.from of an array reads its length live and a hole as undefined", async () => {
    expect(await value("const a = [1, 2]; return Array.from(a, (x, i) => { if (i === 0) a.push(3); return x })")).toEqual([1, 2, 3])
    expect(await value("return Array.from([0, , 2], (x, i) => [x === undefined, i])")).toEqual([[false, 0], [true, 1], [false, 2]])
    expect(await value("return Array.from([1, 2], function (x) { return [x, this.k, arguments.length] }, { k: 5 })")).toEqual([[1, 5, 2], [2, 5, 2]])
  })

  test("Map and Set forEach visit entries live", async () => {
    expect(await value("const out = []; const m = new Map([['a', 1], ['b', 2]]); m.forEach((v, k, mm) => { out.push(k + v, mm === m); if (k === 'a') { m.set('c', 3); m.delete('b') } }); return out")).toEqual(["a1", true, "c3", true])
    expect(await value("const out = []; const s = new Set([1]); s.forEach(function (v, k) { out.push(v, k, this.t); if (v === 1) s.add(5) }, { t: 'T' }); return out")).toEqual([1, 1, "T", 5, 5, "T"])
  })

  test("sparse arrays longer than MAX_ARRAY_LENGTH run in native loops instead of failing as corrupt snapshots", async () => {
    expect(
      await value(`
        const a = [1, 2]; a[4294967294] = "end"
        const stop = (f) => { try { return f() } catch (v) { return v } }
        const s = []; s[10_002_432] = 7
        return [
          a.some(() => true),
          a.every(() => false),
          a.find(() => true),
          a.findIndex((x) => x === 2),
          a.findLast((x) => x === "end"),
          a.findLastIndex((x) => x === "end"),
          stop(() => a.forEach((x, i) => { if (i === 1) throw [i, x] })),
          stop(() => a.filter((x, i) => { if (i === 1) throw [i, x]; return true })),
          stop(() => a.reduce((acc, x, i) => { if (i === 1) throw acc + x; return acc + x }, 0)),
          stop(() => a.reduceRight((_, x, i) => { throw [i, x] }, 0)),
          stop(() => a.flatMap((x, i) => { if (i === 1) throw [i, x]; return [x] })),
          [s].flatMap((x) => x),
          stop(() => a.map((x) => x)).name,
        ]
      `),
    ).toEqual([true, false, 1, 1, "end", 4294967294, [1, 2], [1, 2], 3, [4294967294, "end"], [1, 2], [7], "RangeError"])
  })
})

describe("host functions as callbacks", () => {
  test("get copies, through host calls", async () => {
    expect(await value("const a = [{ k: 1 }, { k: 2 }]; const r = a.map(bump); return [a[0].k, a[1].k, r]")).toEqual([1, 2, [99, 99]])
    expect(await value("const a = [{ k: 1 }]; const r = a.filter(bump); return [a[0].k, r[0] === a[0]]")).toEqual([1, true])
    expect(await value("return [3, 1, 2, 5, 4].sort(compare)")).toEqual([1, 2, 3, 4, 5])
    expect((await error("[3, 1, 2].sort(thenable)")).message).toContain("Unary operators require data values")
    expect(await value("return await Promise.all([1, 2, 3].map(later))")).toEqual([3, 6, 9])
    expect(await value("return await Promise.all([1, 2, 3].map(durable))")).toEqual([10, 20, 30])
    expect(await value("return [[1, 2, 3].some(bump), [1, 2, 3].findIndex(bump), [1, 2].flatMap(bump), Array.from([1, 2], bump)]")).toEqual([true, 0, [2, 4], [2, 4]])
    expect(await value("const s = []; new Map([[1, { k: 1 }]]).forEach((v) => s.push(bump(v), v.k)); return s")).toEqual([99, 1])
  })

  test("a run suspended while host calls made in a loop are pending resumes to the same result", async () => {
    const code = `const xs = Array.from({ length: 40 }, (_, i) => i)
      const calls = xs.map(later)
      const durables = xs.filter((x) => x % 7 === 0).map(durable)
      return [(await Promise.all(calls)).reduce((a, b) => a + b), await Promise.all(durables)]`
    const expected = await value(code)
    let program = runtime.program(code)
    let suspends = 0
    while (suspends < 3) {
      const running = program.run()
      await wait(1)
      const out = await program.suspend()
      if (out.ok !== "suspended") break
      expect(await running).toBe(out)
      suspends++
      program = runtime.resume(toBytes(out.state))
    }
    expect(suspends).toBeGreaterThan(0)
    const final = suspends === 3 ? await program.run() : undefined
    if (final !== undefined) expect(final).toMatchObject({ ok: true, value: expected })
  })
})

describe("only the prelude has the native loop", () => {
  test("a program's $Each is an unknown name, and the prelude's loop helpers are out of reach", async () => {
    expect(await value("try { return $Each(0, [1], (x) => x, undefined, 1, -1, 1, [], undefined, 0, undefined) } catch (e) { return [e.name, e.message] }")).toEqual(["ReferenceError", "Unknown identifier '$Each'."])
    expect(await value("return [typeof mapItems, typeof filterItems, typeof findItem, typeof collectionForEach, typeof sortWith, typeof $Call, typeof $ArrayValues, typeof $vmGetElem]")).toEqual(Array(8).fill("undefined"))
  })

  test("callbacks see the program's array and values, never the loop's state", async () => {
    expect(await value("const seen = []; const a = [1, 2]; a.map(function (x, i, arr) { seen.push(this === undefined, arguments.length, arr === a) }); return seen")).toEqual([true, 3, true, true, 3, true])
    expect(await value("const seen = []; [3, 1, 2].sort(function (a, b) { seen.push(this === undefined, arguments.length, typeof a) ; return a - b }); return seen.slice(0, 3)")).toEqual([true, 2, "number"])
    expect(await value("const seen = []; [1, 2].reduce(function (acc, x, i, arr) { seen.push(arguments.length, Array.isArray(arr)); return acc }, 0); return seen")).toEqual([4, true, 4, true])
  })
})

// Round-trip mode saves and restores at every few instructions, so a run is too slow to reach the loops here in time;
// it restores every loop window as saved anyway.
describe.skipIf(process.env.PSYCHOSCRIPT_ROUNDTRIP === "1")("restored loop state", () => {
  type Saved = { records: Array<{ t: string; f: Array<unknown>; v: Array<unknown> }> }

  // A run suspended inside the prelude function `name`, and the start of that frame's loop window in its registers.
  const suspendedIn = async (code: string, name: string, size: number) => {
    let program = runtime.program(code)
    for (let attempt = 0; attempt < 200; attempt++) {
      program.run()
      await wait(2)
      const out = await program.suspend()
      if (out.ok !== "suspended") break
      const bytes = toBytes(out.state)
      const saved = JSON.parse(new TextDecoder().decode(bytes)) as Saved
      const frames = saved.records.filter((record) => record.t === "Frame")
      const at = frames.findIndex((frame) => JSON.stringify(frame.f[0]) === JSON.stringify(["i", `%Prelude%.${name}`]))
      if (at >= 0) {
        const frame = frames[at]!
        const regs = saved.records[(frame.f[4] as [string, number])[1]]!.v
        // While its callback runs, the window's last slot (the callback's result) is not on the stack.
        const start = (frame.f[3] as number) - (at < frames.length - 1 ? size - 1 : size)
        return { saved, regs, start, frame }
      }
      program = runtime.resume(bytes)
    }
    throw new Error(`never suspended inside ${name}`)
  }

  // With a timeout, so a forged state that makes one native step run on fails the test instead of stalling it.
  const limited = Runtime.make({ globals, limits: { timeoutMs: 2000 } })
  const resumed = async (saved: Saved) => {
    try {
      return await limited.resume(new TextEncoder().encode(JSON.stringify(saved))).run()
    } catch (caught) {
      return caught
    }
  }

  const sortCode = "const xs = Array.from({ length: 200000 }, (_, i) => (i * 7919) % 200003); xs.sort((a, b) => a - b); return [xs[0], xs[199999]]"
  const mapCode = "const xs = Array.from({ length: 20000 }, (_, i) => i); let n = 0; for (let r = 0; r < 400; r++) n += xs.map((x) => x + r)[19999]; return n"

  test("an untouched one resumes", async () => {
    const sort = await suspendedIn(sortCode, "sortWith", 9)
    expect(await resumed(sort.saved)).toMatchObject({ ok: true, value: [0, 200002] })
    const map = await suspendedIn(mapCode, "mapItems", 10)
    expect(await resumed(map.saved)).toMatchObject({ ok: true })
  }, 60_000)

  test("a tampered sort merge is refused with a SnapshotError", async () => {
    const cases: Array<(window: { regs: Array<unknown>; start: number; saved: Saved }) => void> = [
      ({ regs, start }) => (regs[start] = 5),
      ({ regs, start }) => (regs[start + 3] = 2.5),
      ({ regs, start }) => (regs[start + 4] = -5),
      ({ regs, start }) => (regs[start + 5] = 1e15),
      ({ regs, start, saved }) => {
        // An array is saved as its record, whose first field is the list of its items.
        const array = saved.records[(regs[start + 2] as [string, number])[1]]!
        const merges = saved.records[(array.f[0] as [string, number])[1]]!.v
        const merge = regs[start + 3] as number
        merges[merge + 1] = 1e12
        merges[merge + 2] = 1e12
      },
    ]
    for (const change of cases) {
      const window = await suspendedIn(sortCode, "sortWith", 9)
      change(window)
      const outcome = await resumed(window.saved)
      expect(outcome).toBeInstanceOf(SnapshotError)
      expect((outcome as Error).message).toContain("a built-in loop's saved state is out of range")
    }
  }, 60_000)

  test("a tampered Map forEach window is refused with a SnapshotError", async () => {
    const code = "const m = new Map(Array.from({ length: 20000 }, (_, i) => [i, i])); let n = 0; for (let r = 0; r < 400; r++) m.forEach((v) => { n += v }); return n"
    const cases: Array<(window: { regs: Array<unknown>; start: number }) => void> = [
      ({ regs, start }) => (regs[start] = 1),
      ({ regs, start }) => (regs[start + 3] = ["u"]),
    ]
    for (const change of cases) {
      const window = await suspendedIn(code, "collectionForEach", 5)
      change(window)
      expect(await resumed(window.saved)).toBeInstanceOf(SnapshotError)
    }
  }, 60_000)

  test("a tampered find window is refused with a SnapshotError", async () => {
    const code = "const xs = Array.from({ length: 20000 }, (_, i) => i); let n = 0; for (let r = 0; r < 400; r++) n += xs.findIndex((x) => x === 19999 - r); return n"
    const cases: Array<(window: { regs: Array<unknown>; start: number }) => void> = [
      ({ regs, start }) => (regs[start + 6] = 3),
      ({ regs, start }) => (regs[start + 5] = 0),
      ({ regs, start }) => (regs[start + 3] = -1),
    ]
    for (const change of cases) {
      const window = await suspendedIn(code, "findItem", 10)
      change(window)
      expect(await resumed(window.saved)).toBeInstanceOf(SnapshotError)
    }
  }, 60_000)

  test("a tampered map window is refused with a SnapshotError", async () => {
    const cases: Array<(window: { regs: Array<unknown>; start: number }) => void> = [
      ({ regs, start }) => (regs[start + 3] = 1e12),
      ({ regs, start }) => (regs[start + 4] = 5e8),
      ({ regs, start }) => (regs[start + 4] = "a"),
      ({ regs, start }) => (regs[start + 5] = 3),
      ({ regs, start }) => (regs[start + 6] = 7),
    ]
    for (const change of cases) {
      const window = await suspendedIn(mapCode, "mapItems", 10)
      change(window)
      const outcome = await resumed(window.saved)
      expect(outcome).toBeInstanceOf(SnapshotError)
    }
  }, 60_000)
test("forged merges are refused: an empty half, shared arrays", async () => {
    const cases: Array<(window: { regs: Array<unknown>; start: number; saved: Saved }) => void> = [
      ({ regs, start, saved }) => {
        const array = saved.records[(regs[start + 2] as [string, number])[1]]!
        const merges = saved.records[(array.f[0] as [string, number])[1]]!.v
        merges.length = 0
        for (let i = 0; i < 50_000; i++) merges.push(0, 0, 10_000)
        const merged = saved.records[(regs[start + 6] as [string, number])[1]]!
        saved.records[(merged.f[0] as [string, number])[1]]!.v.length = 0
        regs[start + 3] = -3
        regs[start + 7] = 0
      },
      ({ regs, start }) => (regs[start + 6] = regs[start]),
      ({ regs, start }) => (regs[start + 2] = regs[start]),
    ]
    for (const change of cases) {
      const window = await suspendedIn(sortCode, "sortWith", 9)
      change(window)
      expect(await resumed(window.saved)).toBeInstanceOf(SnapshotError)
    }
  }, 60_000)

  test("a forged table cursor is refused", async () => {
    const code = "const m = new Map(Array.from({ length: 20000 }, (_, i) => [i, i])); let n = 0; for (let r = 0; r < 400; r++) m.forEach((v) => { n += v }); return n"
    const cases: Array<(position: Array<unknown>) => void> = [
      (position) => (position[0] = 1.5),
      (position) => (position[0] = "0"),
      (position) => (position[0] = -5),
      (position) => (position[0] = 1e9),
      (position) => (position[1] = "no"),
      (position) => (position[4] = 42),
    ]
    for (const change of cases) {
      const window = await suspendedIn(code, "collectionForEach", 5)
      const position = window.saved.records.find((record) => record.t === "Position")!
      change(position.f)
      expect(await resumed(window.saved)).toBeInstanceOf(SnapshotError)
    }
  }, 60_000)

  test("a forged array window is refused: index past the end, a backward step, the window over locals, wrong types", async () => {
    const findCode = "const xs = Array.from({ length: 20000 }, (_, i) => i); let n = 0; for (let r = 0; r < 400; r++) n += xs.findIndex((x) => x === 19999 - r); return n"
    const filterCode = "const xs = Array.from({ length: 20000 }, (_, i) => i); let n = 0; for (let r = 0; r < 400; r++) n += xs.filter((x) => x > r).length; return n"
    const cases: Array<[string, string, (window: { regs: Array<unknown>; start: number; frame: Saved["records"][number] }) => void]> = [
      [findCode, "findItem", ({ regs, start }) => ((regs[start + 4] = 20000), (regs[start + 8] = 1))],
      [filterCode, "filterItems", ({ regs, start }) => ((regs[start + 4] = 20000), (regs[start + 8] = 1))],
      [mapCode, "mapItems", ({ regs, start }) => (regs[start + 5] = -1)],
      [filterCode, "filterItems", ({ regs, start }) => (regs[start + 5] = -1)],
      [mapCode, "mapItems", ({ regs, start }) => (regs[start] = 5)],
      [mapCode, "mapItems", ({ regs, start }) => (regs[start + 1] = 5)],
      [
        mapCode,
        "mapItems",
        ({ regs, start, frame }) => {
          // The window one slot lower: its first value would be the frame's last local.
          regs.splice(start, 1)
          frame.f[3] = (frame.f[3] as number) - 1
        },
      ],
    ]
    for (const [code, name, change] of cases) {
      const window = await suspendedIn(code, name, 10)
      change(window)
      expect(await resumed(window.saved)).toBeInstanceOf(SnapshotError)
    }
  }, 120_000)
})

