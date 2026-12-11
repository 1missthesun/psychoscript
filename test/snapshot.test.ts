import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import { Runtime } from "../src/effect/index.js"
import { Runtime as PromiseRuntime } from "../src/index.js"
import { createBuiltins } from "../src/runtime/intrinsics.js"
import { Interpreter } from "../src/runtime/interpreter.js"
import { Obj } from "../src/runtime/objects.js"
import { base64, base64Loop, decode, encode, fromBase64, fromBase64Loop, walkGraph } from "../src/snapshot/codec.js"
import { type Snapshot, SnapshotError, toBytes } from "../src/snapshot/snapshot.js"
import { hashOf } from "../src/code.js"
import { compileSource } from "../src/compiler/compile.js"
import { moduleUrl, parseVmSource, runProgram } from "./run.js"
import { buildId } from "../src/snapshot.js"
import { Mode } from "../src/vm.js"

// The VM's snapshots: a run saved and restored into a fresh runtime anywhere it slices goes on as if it never stopped.

const programs: Record<string, string> = {
  "a UTF-8 decoder with unread bytes after a fatal stream error": `
    const decoder = new TextDecoder('utf8', { fatal: true })
    try { decoder.decode(new Uint8Array([255, 65, 66, 67, 68]), { stream: true }) }
    catch (error) { return [error.name, decoder.decode()] }`,
  "a UTF-8 decoder with pending bytes and a consumed BOM": `
    const decoder = new TextDecoder('utf8', { fatal: true })
    const start = decoder.decode(new Uint8Array([0xef, 0xbb, 0xbf, 0xef]), { stream: true })
    return [start, decoder.decode(new Uint8Array([0xbb, 0xbf]))]`,
  "a Buffer keeps its type and bytes": `
    const buffer = Buffer.from("héllo")
    let total = 0
    for (const byte of buffer) total += byte
    return [Buffer.isBuffer(buffer), buffer.toString(), buffer.toString("base64"), total]`,
  "BigInts on the stack, in locals and in collections": `
    let factorial = 1n
    const steps = new Map()
    for (let i = 1n; i <= 30n; i++) { factorial *= i; steps.set(i, factorial) }
    return [String(factorial), String(steps.get(20n)), typeof [...steps.keys()][0]]`,
  "`i++;` and `i--;` on locals holding numbers, BigInts, strings and objects": `
    let s = 0
    for (let i = 0; i < 2000; i++) s += i
    let down = 0
    for (let j = 500; j > 0; j--) down += j
    let big = 0n
    for (let k = 0; k < 50; k++) big++
    let str = "7"
    for (let k = 0; k < 50; k++) str++
    let objects = 0
    for (let k = 0; k < 50; k++) { let o = { n: k, valueOf() { return this.n } }; o++; objects += o }
    return [s, down, String(big), str, objects]`,
  "closures over per-iteration bindings": `
    const fns = []
    for (let i = 0; i < 5; i++) fns.push(() => i * 2)
    let total = 0
    for (const f of fns) total += f()
    return [fns.map((f) => f()), total]`,
  "recursion several frames deep": `
    function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2) }
    const walk = (node, depth) => node === null ? depth : walk(node.next, depth + 1)
    return [fib(12), walk({ next: { next: { next: null } } }, 0)]`,
  "finally levels, labels and pending returns": `
    const out = []
    function f(x) {
      try {
        try { if (x > 1) return "r" + x; out.push("t" + x) } finally { out.push("inner" + x) }
      } finally {
        out.push("outer" + x)
        for (let i = 0; i < 2; i++) out.push("loop" + i)
      }
      return "n" + x
    }
    outer: for (let i = 0; i < 4; i++) {
      for (let j = 0; j < 3; j++) {
        try { if (j === 1) continue outer; if (i === 3) break outer } finally { out.push(i + ":" + j) }
      }
    }
    return [f(1), f(2), out]`,
  "a custom iterator in mid-iteration, and destructuring": `
    const log = []
    const it = { i: 0, [Symbol.iterator]() { return this }, next() { this.i++; return { value: this.i, done: this.i > 4 } }, return() { log.push("closed"); return {} } }
    for (const x of it) { log.push(x); if (x === 3) break }
    const [a, b = a * 10, ...rest] = [1, undefined, 3, 4]
    const { p, q: { r = 5 } = {}, ...others } = { p: 1, s: 2, t: 3 }
    return [log, a, b, rest, p, r, others]`,
  "a tagged template keeps its strings object": `
    const seen = new Set()
    const tag = (strings, ...values) => { seen.add(strings); return strings.raw.join("|") + values.join(",") }
    let text = ""
    for (let i = 0; i < 4; i++) text += tag\`a\${i}b\`
    return [text, seen.size]`,
  "prelude callbacks and sorts are interrupted and continue": `
    const xs = Array.from({ length: 30 }, (_, i) => (i * 7) % 30)
    const sorted = [...xs].sort((a, b) => a - b)
    const groups = Object.groupBy(xs, (x) => (x % 3 === 0 ? "three" : "other"))
    const mapped = xs.map((x) => x * 2).filter((x) => x % 4 === 0).reduce((a, b) => a + b, 0)
    return [sorted, groups.three.length, mapped, new Map(xs.map((x) => [x, x])).size]`,
  "JSON with toJSON, replacers and revivers": `
    const value = { a: [1, { b: 2, toJSON() { return { c: 3 } } }], d: new Date(0) }
    const text = JSON.stringify(value, (k, v) => (typeof v === "number" ? v + 1 : v), 2)
    return [text, JSON.parse('{"a":[1,2,{"b":3}]}', (k, v) => (typeof v === "number" ? v * 10 : v))]`,
  "errors keep their types and locations": `
    const caught = []
    for (let i = 0; i < 3; i++) {
      try { if (i === 0) null.x; if (i === 1) undefinedName; if (i === 2) throw new RangeError("r" + i) }
      catch (e) { caught.push(e.name + ": " + e.message) }
    }
    return caught`,
  "implicit conversions run program code": `
    let calls = 0
    const o = { valueOf() { calls++; return 2 }, toString() { calls++; return "k" } }
    const t = {}
    t[o] = 1
    return [o + 1, o * o, \`\${o}\`, t.k, calls, String(o).padStart(3, "-")]`,
  "logs and changed built-ins survive": `
    Array.prototype.extra = function () { return this.length }
    Object.freeze(Math)
    for (let i = 0; i < 3; i++) console.log("line", i)
    return [[1, 2, 3].extra(), Object.isFrozen(Math)]`,
  "console counts and groups survive": `
    console.group("g")
    for (let i = 0; i < 4; i++) { console.count(); await null }
    console.groupEnd()
    console.count()
    return null`,
  "an error's stack, made before a slice and read after": `
    function make() { return new TypeError("bad") }
    const made = make()
    let caught
    try { null.x } catch (error) { caught = error }
    for (let i = 0; i < 5; i++) await null
    return [made.stack, caught.stack]`,
  "an error's stack header, named after a slice and read after another": `
    const unread = new Error("bad")
    const read = new Error("worse")
    read.stack
    for (let i = 0; i < 3; i++) await null
    unread.name = "Late"
    read.name = "Late"
    for (let i = 0; i < 3; i++) await null
    return [unread.stack, read.stack]`,
  "built-in functions the program changed": `
    delete Object.prototype.valueOf.length
    String.prototype.split.tag = "changed"
    let n = 0
    for (let i = 0; i < 5; i++) n += i
    return [Object.hasOwn(Object.prototype.valueOf, "length"), "a,b".split(","), String.prototype.split.tag, n]`,
  "the program's result is copied out after a slice in the boundary walk": `
    const rows = []
    for (let i = 0; i < 5; i++) rows.push({ i, toJSON() { return { row: this.i } } })
    return rows`,
}

describe("round trips", () => {
  for (const [name, code] of Object.entries(programs)) {
    test(name, () => {
      const straight = runProgram(code)
      expect(straight.ok).toBe(true)
      let trips = 0
      const tripped = runProgram(code, { roundTrip: { every: 1, max: 1000 }, onTrip: () => trips++ })
      expect(tripped).toEqual(straight)
      expect(trips).toBeGreaterThan(0)
    })
  }

  test("a failing program fails the same way, at the same place", () => {
    const code = `let s = 0\nfor (let i = 0; i < 10; i++) s += i\nconst o = null\nreturn o.missing`
    const straight = runProgram(code)
    expect(straight.ok).toBe(false)
    expect(runProgram(code, { roundTrip: { every: 1 } })).toEqual(straight)
  })
})

/** A runtime the way `execute.ts` makes one, with no host globals. */
const runtime = () =>
  new Interpreter<never>({
    builtins: createBuiltins(),
  }) as Interpreter<unknown>

const parse = (code: string) => {
  const parsed = parseVmSource(code)
  if (!parsed.ok) throw new Error(parsed.error.message)
  return parsed.source
}

const restoreOptions = {
  parse,
  interruption: () => {
    throw new Error("no interruption")
  },
}

/** A snapshot as JSON, to tamper with. */
type Saved = {
  readonly format: number
  readonly header: Snapshot["header"]
  readonly records: Array<{ readonly t: string; readonly f: Array<unknown>; readonly o?: Array<unknown> }>
  readonly strings?: ReadonlyArray<string>
}

/** A VM sliced once inside a loop, and its state. */
const sliced = (code = `let n = 0\nfor (let i = 0; i < 10; i++) { try { n += i } finally { n += 0 } }\nreturn n`) => {
  const vm = runtime().vm
  vm.start(parse(code))
  vm.tripEvery = 3
  expect(vm.run().kind).toBe("slice")
  const { snapshot, lost } = vm.capture({ strict: true })
  expect(lost).toEqual([])
  return JSON.parse(JSON.stringify(snapshot)) as Saved
}

const frameOf = (snapshot: ReturnType<typeof sliced>) => snapshot.records.find((record) => record.t === "Frame")!

/** A saved frame's registers, a record of their own. */
const regsOf = (snapshot: ReturnType<typeof sliced>) => {
  const ref = frameOf(snapshot).f[4] as [string, number]
  return (snapshot.records[ref[1]] as unknown as { v: Array<unknown> }).v
}

const refusal = (snapshot: unknown) => {
  try {
    runtime().vm.restore(snapshot, restoreOptions)
  } catch (error) {
    expect(error).toBeInstanceOf(SnapshotError)
    return (error as Error).message
  }
  throw new Error("the snapshot was restored")
}

/** The state of a VM sliced `slices` times. */
const savedAfter = (code: string, slices: number) => {
  const vm = runtime().vm
  vm.start(parse(code))
  vm.tripEvery = 3
  for (let at = 0; at < slices; at++) expect(vm.run().kind).toBe("slice")
  return JSON.parse(JSON.stringify(vm.capture({ strict: true }).snapshot)) as Saved
}

describe("snapshots of failure locations", () => {
  const loop = "let n = 0\nfor (let i = 0; i < 50; i++) n += i\nreturn n"
  const failures = savedAfter(
    `async function f() { throw 42 }\nasync function g() { null.x }\nf().catch(() => {})\ng().catch(() => {})\nconst e = new Error("x")\n${loop}`,
    12,
  )
  const record = (saved: Saved, type: string) => saved.records.find((record) => record.t === type)!
  const forged = (change: (saved: Saved) => void) => {
    const saved = structuredClone(failures)
    change(saved)
    return refusal(saved)
  }
  const evil = "\n    at evil (/etc/passwd:1:1)"

  test("refuse a stack that is not stack lines", () => {
    expect(forged((saved) => (record(saved, "Throw").f[2] = evil))).toContain("not stack lines")
    expect(forged((saved) => (record(saved, "Throw").f[2] = ["s", "iterator"]))).toContain("not stack lines")
    expect(forged((saved) => (record(saved, "PendingThrow").f[5] = evil))).toContain("not stack lines")
    expect(
      forged((saved) => {
        const props = saved.records.find((record) => record.t === "ErrorObj" && record.o?.includes("stack"))!.o!
        props[props.indexOf("stack") + 1] = evil
      }),
    ).toContain("stack stack is not an error's")
    expect(
      forged((saved) => {
        const at = saved.records.findIndex((record) => record.t === "Throw")
        saved.records[at] = { t: "Error", c: "HostFailure", m: "x", e: ["kind", "K", "trace", evil] } as never
      }),
    ).toContain("not stack lines")
  })

  test("refuse stack lines with other line breaks or unbalanced parentheses", () => {
    for (const trace of [
      "\n    at a\r    at evil (<program>:1:1)",
      "\n    at a\u2028b (<program>:1:1)",
      "\n    at a\u2029b (<program>:1:1)",
      "\n    at evil (<program>:1:1",
      "\n    at <program>:1:1)",
    ]) {
      expect(forged((saved) => (record(saved, "Throw").f[2] = trace))).toContain("not stack lines")
    }
  })

  test("refuse a location that is not a program node", () => {
    const object = failures.records.findIndex((record) => record.t === "Object")
    expect(forged((saved) => (record(saved, "Throw").f[1] = ["r", object]))).toContain("not a program node")
  })

  const chain = `async function inner() { await null; let n = 0; for (let i = 0; i < 50; i++) n += i; throw new Error("x") }
async function outer() { await inner() }
await outer()`
  // The first async frame saved is the one running, inner's.
  const inner = (saved: Saved) => saved.records.find((record) => record.t === "Frame" && record.f[7] === Mode.ASYNC)!

  test("refuse an async frame that settles no promise", () => {
    const saved = savedAfter(chain, 9)
    inner(saved).f[8] = ["u"]
    expect(refusal(saved)).toContain("does not settle a promise")
  })

  test("a forged promise or await reaction ends the stack instead of failing the host", () => {
    const ref = (saved: Saved, value: unknown) => saved.records[(value as [string, number])[1]]!
    const noPromise = savedAfter(chain, 9)
    ref(noPromise, inner(noPromise).f[8]).f[2] = ["u"]
    const notFrame = savedAfter(chain, 9)
    const promise = ref(notFrame, ref(notFrame, inner(notFrame).f[8]).f[2])
    const reaction = ref(notFrame, (ref(notFrame, promise.f[2]) as unknown as { v: Array<unknown> }).v[0])
    const kindKey = (key: unknown) => (typeof key === "number" ? notFrame.strings?.[key] : key)
    const object = notFrame.records.findIndex(
      (record) => record.t === "Object" && kindKey((record as unknown as { e: Array<unknown> }).e[0]) === "kind",
    )
    ;(ref(notFrame, (reaction as unknown as { e: Array<unknown> }).e[3]) as unknown as { v: Array<unknown> }).v = [
      ["r", object],
    ]
    for (const saved of [noPromise, notFrame]) {
      const vm = runtime().vm
      vm.restore(saved, restoreOptions)
      expect(vm.stackTrace()).toMatch(/^\n {4}at inner \(<program>:1:\d+\)$/)
    }
  })

  test("an await cycle in a forged snapshot still ends the stack", () => {
    const saved = savedAfter(chain, 9)
    const frame = saved.records.indexOf(inner(saved))
    const resolving = saved.records[(inner(saved).f[8] as [string, number])[1]]!
    const promise = saved.records[(resolving.f[2] as [string, number])[1]]!
    const reactions = saved.records[(promise.f[2] as [string, number])[1]] as unknown as { v: Array<[string, number]> }
    const reaction = saved.records[reactions.v[0]![1]] as unknown as { e: Array<unknown> }
    const frames = saved.records[(reaction.e[3] as [string, number])[1]] as unknown as { v: Array<unknown> }
    frames.v = [["r", frame]]
    const vm = runtime().vm
    vm.restore(saved, restoreOptions)
    expect(vm.stackTrace()).toStartWith("\n    at inner (<program>:1:")
  })
})

describe("snapshots", () => {
  test("hold code by source and function index, with the source's bytecode hash, and never bytecode", () => {
    const snapshot = sliced()
    expect(snapshot.format).toBe(5)
    const source = snapshot.header.sources[0]!
    expect(source.id).toBe("main")
    expect(source.bytecode).toBe(hashOf(compileSource(parse(source.code))))
    const frame = frameOf(snapshot)
    expect(frame.f[1]).toEqual(["x", ["code", "main", 0]])
    expect(JSON.stringify(snapshot)).not.toContain('"code":[')
  })

  test("a restored VM runs to the same result", () => {
    const vm = runtime().vm
    vm.restore(sliced(), restoreOptions)
    const stop = vm.run()
    expect(stop).toEqual({ kind: "done", completion: { ok: true, value: 45 } })
  })

  test("a duplicate property key keeps the final slot's accessor kind", () => {
    const snapshot = sliced(`const o = { get x() { return 1 } }
let n = 0
for (let i = 0; i < 10; i++) n += i
return o.x`)
    const record = snapshot.records.find((record) => record.t === "Obj" && record.o?.[0] === "x")!
    record.o!.push("x", 2, 7)
    const host = runtime()
    host.vm.restore(snapshot, restoreOptions)
    const restored = host.vm.frames[0]!.regs.find((value) => value instanceof Obj && value.props.has("x"))!
    expect(restored).toBeInstanceOf(Obj)
    expect((restored as Obj).hasProgramAccessors).toBe(false)
    expect(host.vm.run()).toEqual({ kind: "done", completion: { ok: true, value: 2 } })
  })

  test("capturing changes nothing the run sees", () => {
    const vm = runtime().vm
    vm.start(parse(`let n = 0\nfor (let i = 0; i < 10; i++) n += i\nreturn n`))
    vm.tripEvery = 2
    for (let stop = vm.run(); ; stop = vm.run()) {
      if (stop.kind !== "slice") {
        expect(stop).toEqual({ kind: "done", completion: { ok: true, value: 45 } })
        break
      }
      vm.capture({ strict: true })
    }
  })

  test("the build id is stable", () => {
    expect(buildId()).toBe(buildId())
  })

  test("are refused by another build, or when a source compiles to other bytecode", () => {
    expect(refusal({ ...sliced(), header: { ...sliced().header, build: "0.0.0+0" } })).toContain(
      "another psychoscript build",
    )
    const snapshot = sliced()
    const sources = [{ ...snapshot.header.sources[0]!, bytecode: "0000000000000000" }]
    expect(refusal({ ...snapshot, header: { ...snapshot.header, sources } })).toContain("other bytecode")
  })

  test("check every frame against its code before anything runs", () => {
    const tamper = (change: (frame: Array<unknown>) => void) => {
      const snapshot = sliced()
      change(frameOf(snapshot).f)
      return refusal(snapshot)
    }
    expect(tamper((frame) => (frame[2] = 100_000))).toContain("pc")
    expect(tamper((frame) => (frame[2] = 1.5))).toContain("pc")
    expect(tamper((frame) => (frame[3] = 0))).toContain("stack pointer")
    expect(tamper((frame) => (frame[7] = 99))).toContain("mode")
    expect(tamper((frame) => (frame[1] = ["x", ["code", "main", 99]]))).toContain("unknown external value")
  })

  test("a hole on the operand stack is refused", () => {
    const vm = runtime().vm
    vm.start(
      parse(`function f(a, b) { return a + b }\nlet s = 0\nfor (let i = 0; i < 3; i++) s = s + f(i, 1)\nreturn s`),
    )
    vm.tripEvery = 1
    expect(vm.run().kind).toBe("slice")
    const snapshot = JSON.parse(JSON.stringify(vm.capture({ strict: true }).snapshot))
    const regs = regsOf(snapshot)
    const code = compileSource(parse(snapshot.header.sources[0].code))[0]!
    expect(regs.length).toBeGreaterThan(code.locals)
    regs[regs.length - 1] = ["x", "hole"]
    expect(refusal(snapshot)).toContain("hole")
  })

  test("a finally tag out of range is refused", () => {
    const snapshot = sliced()
    const code = compileSource(parse(snapshot.header.sources[0]!.code))[0]!
    regsOf(snapshot)[code.finallies[code.finallyOffsets[0]!]!] = 50
    expect(refusal(snapshot)).toContain("finally tag")
  })
})

describe("suspend", () => {
  test("a sync program suspended mid-loop resumes where it stopped, in a new runtime", async () => {
    const runtime = Runtime.make()
    const code = `
      const seen = []
      let n = 0
      for (let i = 0; i < 400_000; i++) { n = (n + i) % 1_000_003; if (i % 100_000 === 0) seen.push(i) }
      return [n, seen]`
    const expected = await Effect.runPromise(runtime.execute(code))
    const program = runtime.program(code)
    const run = Effect.runPromise(program.run())
    await new Promise((done) => setTimeout(done, 5))
    const suspended = await Effect.runPromise(program.suspend())
    if (suspended.ok !== "suspended") throw new Error("the run ended before it could be suspended")
    expect(await run).toBe(suspended)
    expect(await Effect.runPromise(runtime.resume(suspended.state).run())).toEqual(expected)
  })
})

describe("determinism", () => {
  test("another process compiles the same bytecode and has the same build id", async () => {
    const codes = Object.values(programs)
    const local = { hashes: codes.map((code) => hashOf(compileSource(parse(code)))), build: (runtime(), buildId()) }
    const script = `
      import { hashOf } from ${moduleUrl("../src/code.js")}
      import { compileSource } from ${moduleUrl("../src/compiler/compile.js")}
      import { parseVmSource } from ${moduleUrl("run.js")}
      import { buildId } from ${moduleUrl("../src/snapshot.js")}
      import { createBuiltins } from ${moduleUrl("../src/runtime/intrinsics.js")}
      import { Interpreter } from ${moduleUrl("../src/runtime/interpreter.js")}
      new Interpreter({ builtins: createBuiltins() })
      const codes = ${JSON.stringify(codes)}
      console.log(JSON.stringify({ hashes: codes.map((code) => hashOf(compileSource(parseVmSource(code).source))), build: buildId() }))`
    const child = Bun.spawn(["bun", "-e", script], { stdout: "pipe", stderr: "inherit" })
    expect(JSON.parse(await new Response(child.stdout).text())).toEqual(local)
    expect(await child.exited).toBe(0)
  })
})

describe("string interning and array probe", () => {
  const codecEncodeEnv = {
    nameOf: () => undefined,
    unchanged: () => false,
    anchorOf: () => undefined,
    nodeId: () => undefined,
    lost: [] as Array<string>,
    strict: true,
  }
  const codecDecodeEnv = {
    named: () => undefined,
    anchor: () => undefined,
    node: () => undefined,
    interruption: () => {
      throw new Error("unexpected")
    },
  }

  test("round-trips special strings, prototype keys, lone surrogates, and circular objects", async () => {
    const rt = PromiseRuntime.make()
    const s = rt.experimental.session()
    const bigKey = "repeated_long_property_key_" + "k".repeat(200)
    const tricky = [
      "",
      '["$",0]',
      '["$",0]_long_tag_like_string',
      "\uD800lone_high_surrogate",
      "\uDFFFlone_low_surrogate",
      "null\0byte\0inside_string",
      "\uFEFFbom_prefixed_string",
      "🎉👨‍👩‍👧‍👦_emoji_sequence_string",
    ]
    const setup = await s.eval(`
      const tricky = ${JSON.stringify(tricky)};
      const duplicated = [...tricky, ...tricky];
      const uniqueOnly = "never_repeated_unique_string_value_xyz_987654";
      const makeRow = (n) => {
        const o = Object.create(null);
        o["__proto__"] = tricky[0];
        o["constructor"] = tricky[1];
        o["prototype"] = tricky[2];
        o["toString"] = tricky[3];
        o["hasOwnProperty"] = tricky[4];
        o["valueOf"] = tricky[5];
        o[${JSON.stringify(bigKey)}] = tricky[n % tricky.length];
        return o;
      };
      const shared = makeRow(0);
      const rows = [shared, makeRow(1), makeRow(6), makeRow(7), shared];
      const m = new Map([[tricky[1], tricky[7]], [tricky[6], tricky[1]]]);
      const set = new Set([tricky[7], tricky[6]]);
      return true;
    `)
    expect(setup).toMatchObject({ ok: true })
    const snap = s.save()
    expect(snap.strings).toContain(bigKey)
    expect(snap.strings).toContain("__proto__")
    expect(snap.strings).toContain("constructor")
    expect(snap.strings).toContain('["$",0]_long_tag_like_string')
    expect(snap.strings).not.toContain("never_repeated_unique_string_value_xyz_987654")
    expect(snap.strings).not.toContain("")

    const bytes = toBytes(snap)
    const restored = rt.experimental.restore(bytes)
    const check = await restored.eval(`return {
      sameDup: duplicated.length === 16 && duplicated[3] === "\uD800lone_high_surrogate" && duplicated[11] === duplicated[3],
      highCode: duplicated[3].charCodeAt(0),
      lowCode: duplicated[4].charCodeAt(0),
      protoKey: rows[0]["__proto__"] === "" && rows[1]["constructor"] === '["$",0]' && rows[1]["prototype"] === '["$",0]_long_tag_like_string' && rows[1]["toString"] === duplicated[3],
      bigKey: rows[2][${JSON.stringify(bigKey)}] === duplicated[6] && rows[3][${JSON.stringify(bigKey)}] === duplicated[7],
      shared: rows[0] === rows[4],
      mapOk: m.get('["$",0]') === duplicated[7] && m.get(duplicated[6]) === '["$",0]',
      setOk: set.has(duplicated[7]) && set.has(duplicated[6]),
      uniqueOk: uniqueOnly === "never_repeated_unique_string_value_xyz_987654",
    }`)
    expect(check).toMatchObject({
      ok: true,
      value: {
        sameDup: true,
        highCode: 0xd800,
        lowCode: 0xdfff,
        protoKey: true,
        bigKey: true,
        shared: true,
        mapOk: true,
        setOk: true,
        uniqueOk: true,
      },
    })

    // Direct codec circular object round-trip with repeated keys & values.
    const cyclicA: Record<string, unknown> = { repeated_field_name: "repeated_circular_payload_value" }
    const cyclicB: Record<string, unknown> = { repeated_field_name: "repeated_circular_payload_value", peer: cyclicA }
    cyclicA.peer = cyclicB
    const encodedCyclic = encode([cyclicA], codecEncodeEnv)
    expect(encodedCyclic.strings).toContain("repeated_field_name")
    expect(encodedCyclic.strings).toContain("repeated_circular_payload_value")
    const [decodedCyclic] = decode(JSON.parse(JSON.stringify(encodedCyclic)), codecDecodeEnv) as [Record<string, unknown>]
    expect(decodedCyclic.repeated_field_name).toBe("repeated_circular_payload_value")
    expect((decodedCyclic.peer as Record<string, unknown>).peer).toBe(decodedCyclic)
  })

  test("omits string table when no strings repeat and rejects forged string references", () => {
    const unique = encode([{ a: "one_unique_value_1", b: "two_unique_value_2" }], codecEncodeEnv)
    expect(unique.strings).toBeUndefined()
    expect(decode(JSON.parse(JSON.stringify(unique)), codecDecodeEnv)).toEqual([
      { a: "one_unique_value_1", b: "two_unique_value_2" },
    ])

    const bad = (saved: { roots: ReadonlyArray<unknown>; records: ReadonlyArray<unknown>; strings?: ReadonlyArray<unknown> }) => {
      try {
        decode(saved, codecDecodeEnv)
      } catch (error) {
        expect(error).toBeInstanceOf(SnapshotError)
        return (error as Error).message
      }
      throw new Error("decoded forged snapshot")
    }
    expect(bad({ roots: [["$", 0]], records: [] })).toContain("string 0 does not exist")
    expect(bad({ roots: [["$", -1]], records: [], strings: ["ok"] })).toContain("not a count")
    expect(bad({ roots: [["$", 1.5]], records: [], strings: ["ok"] })).toContain("not a count")
    expect(bad({ roots: [], records: [], strings: [123] })).toContain("not text")
    expect(bad({ roots: [["r", 0]], records: [{ t: "Object", e: [5, 1] }], strings: ["a"] })).toContain("string 5 does not exist")
    expect(
      bad({ roots: [["r", 0]], records: [{ t: "Error", c: "Error", m: "x", e: [0, 1] }], strings: ["__proto__"] }),
    ).toContain("an error field is named __proto__")
  })

  test("round-trips dense, sparse, alternating, boundary, undefined-vs-hole, and raw-bearing large arrays", async () => {
    const rt = PromiseRuntime.make()
    const s = rt.experimental.session()
    const res = await s.eval(`
      const dense = new Array(2000);
      for (let i = 0; i < 2000; i++) dense[i] = i % 5 === 0 ? undefined : i;
      delete dense[7];
      dense.extra = "kept_on_array_props";

      const hugeSparse = [];
      hugeSparse[10_000_000] = 99;

      const leadingSparse = [];
      for (let i = 0; i < 100; i++) leadingSparse[i] = i;
      leadingSparse[10_000_000] = 77;

      const alternating = new Array(2000);
      for (let i = 0; i < 2000; i += 2) alternating[i] = i;

      const third = new Array(2000);
      for (let i = 0; i < 2000; i += 3) third[i] = i;

      const oddSparse = new Array(1025);
      for (let i = 0; i < 512; i++) oddSparse[i] = i;

      const oddDense = new Array(1025);
      for (let i = 0; i < 513; i++) oddDense[i] = i;
    `)
    expect(res).toMatchObject({ ok: true })
    const snap = s.save()
    const restored = rt.experimental.restore(toBytes(snap))
    const check = await restored.eval(`return {
      denseLen: dense.length,
      denseUndefIn: 0 in dense && dense[0] === undefined,
      denseHoleOut: !(7 in dense),
      denseVal: dense[1999],
      denseExtra: dense.extra,
      hugeSparse: hugeSparse.length === 10_000_001 && hugeSparse[10_000_000] === 99 && !(0 in hugeSparse),
      leadingSparse: leadingSparse.length === 10_000_001 && leadingSparse[99] === 99 && !(100 in leadingSparse) && leadingSparse[10_000_000] === 77,
      alt: alternating.length === 2000 && (0 in alternating) && !(1 in alternating) && alternating[1998] === 1998,
      third: third.length === 2000 && (0 in third) && !(1 in third) && third[1998] === 1998,
      oddSparse: oddSparse.length === 1025 && (511 in oddSparse) && !(512 in oddSparse),
      oddDense: oddDense.length === 1025 && (512 in oddDense) && !(513 in oddDense),
    }`)
    expect(check).toMatchObject({
      ok: true,
      value: {
        denseLen: 2000,
        denseUndefIn: true,
        denseHoleOut: true,
        denseVal: 1999,
        denseExtra: "kept_on_array_props",
        hugeSparse: true,
        leadingSparse: true,
        alt: true,
        third: true,
        oddSparse: true,
        oddDense: true,
      },
    })

    // Exact sparse vs dense representation and non-enumerable `raw` traversal for length > 1024.
    const rawTarget = { marker: true }
    const largeWithRaw = new Array(1025).fill("a")
    Object.defineProperty(largeWithRaw, "raw", { value: [rawTarget] })
    const visited = new Set<object | symbol>()
    walkGraph([largeWithRaw], { visit: (v) => visited.add(v) })
    expect(visited.has(rawTarget)).toBe(true)

    const oddSparseHost = new Array(1025)
    for (let i = 0; i < 512; i++) oddSparseHost[i] = i
    const oddDenseHost = new Array(1025)
    for (let i = 0; i < 513; i++) oddDenseHost[i] = i
    expect(encode([oddSparseHost], codecEncodeEnv).records[0]!.s).toBeDefined()
    expect(encode([oddDenseHost], codecEncodeEnv).records[0]!.v).toBeDefined()
  })
})

describe("bytes in snapshots", () => {
  test("the built-in base64 and the loop for engines without it write and read the same text", () => {
    // Bun has the built-ins, so the codec must use them, not the loop.
    expect(base64).not.toBe(base64Loop)
    expect(fromBase64).not.toBe(fromBase64Loop)
    let seed = 7
    for (const length of [0, 1, 2, 3, 4, 5, 0x7fff, 0x8000, 0x8001, 100_003]) {
      const bytes = new Uint8Array(length)
      for (let at = 0; at < length; at++) bytes[at] = seed = (Math.imul(seed, 1103515245) + 12345) >>> 0 >>> 16
      const text = base64(bytes)
      expect(text).toBe(base64Loop(bytes))
      expect(text).toBe(Buffer.from(bytes).toString("base64"))
      expect(fromBase64(text)).toEqual(bytes)
      expect(fromBase64Loop(text)).toEqual(bytes)
      expect(fromBase64(text).buffer.byteLength).toBe(length)
    }
  })

  test("an ArrayBuffer's bytes survive a session save and restore", async () => {
    const runtime = PromiseRuntime.make()
    const session = runtime.experimental.session()
    const made = await session.eval(
      "const bytes = new Uint8Array(70000); for (let i = 0; i < bytes.length; i++) bytes[i] = (i * 31) & 255; bytes.length",
    )
    expect(made).toMatchObject({ ok: true })
    const restored = runtime.experimental.restore(toBytes(session.save()))
    expect(
      await restored.eval("let ok = bytes.byteLength === 70000; for (let i = 0; i < bytes.length; i++) if (bytes[i] !== ((i * 31) & 255)) ok = false; ok"),
    ).toMatchObject({ ok: true, value: true })
  })
})
