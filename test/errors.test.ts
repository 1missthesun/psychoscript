import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import { Code } from "../src/code.js"
import { Host } from "../src/effect/host-function.js"
import { execute, search } from "./run.js"

// One failure is one program error object, and rethrowing it keeps the diagnostic it started with.
const run = (code: string) => execute(code, undefined, { globals: () => ({ search }) })
const value = async (code: string) => {
  const result = await run(code)
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return result.value
}
const error = async (code: string) => {
  const result = await run(code)
  if (result.ok) throw new Error(`expected failure, got value ${JSON.stringify(result.value)}`)
  return result.error
}

describe("source syntax", () => {
  test("reports a syntax error with its location, what code must look like and the source there", async () => {
    expect(await error(`const = 1`)).toEqual({
      kind: "ParseError",
      message:
        "SyntaxError: Unexpected token '='. Code must be plain JavaScript written as a program body.\n    at <program>:1:7\n\n> 1 | const = 1\n    |       ^",
      location: { line: 1, column: 7 },
    })
  })

  test("explains that exports aren't available", async () => {
    expect(await error(`const x = 1\nexport { x }`)).toEqual({
      kind: "ParseError",
      message:
        "SyntaxError: Exports aren't available. Return the result instead.\n    at <program>:2:1\n\n  1 | const x = 1\n> 2 | export { x }\n    | ^",
      location: { line: 2, column: 1 },
    })
  })

  test("rejects TypeScript-only syntax", async () => {
    const failure = await error(`const value: number = 1; return value`)
    expect(failure.kind).toBe("ParseError")
    expect(failure.message).toStartWith("SyntaxError: Unexpected token ':'. Code must be plain JavaScript")
    expect(failure.location).toEqual({ line: 1, column: 12 })
  })

  test("locates a syntax error on a later line", async () => {
    const failure = await error("const a = 1\nconst b = 2\nreturn a +* b")
    expect(failure.message).toBe(
      "SyntaxError: Unexpected token '*'. Code must be plain JavaScript written as a program body.\n    at <program>:3:11\n\n  2 | const b = 2\n> 3 | return a +* b\n    |           ^",
    )
    expect(failure.location).toEqual({ line: 3, column: 11 })
  })

  test("names the unexpected token", async () => {
    const reasons = await Promise.all(
      ["return 1 +", "x = 1 'a'", "const `a`", "x = 1 2", "x = 1 .5", "x = 1 if", "x = 1 été", "f(>>>= 1)", "a ) b"].map(
        async (code) => (await error(code)).message.split(". Code must")[0],
      ),
    )
    expect(reasons).toEqual([
      "SyntaxError: Unexpected end of input",
      "SyntaxError: Unexpected string",
      "SyntaxError: Unexpected template string",
      "SyntaxError: Unexpected number",
      "SyntaxError: Unexpected number",
      "SyntaxError: Unexpected token 'if'",
      "SyntaxError: Unexpected identifier 'été'",
      "SyntaxError: Unexpected token '>>>='",
      "SyntaxError: Unexpected token ')'",
    ])
  })

  test("shows the 120 units of a long line around the error", async () => {
    const failure = await error(`const a = 1\n\t${"x".repeat(200)} ) ${"y".repeat(200)}`)
    expect(failure.message.split("\n").slice(3)).toEqual([
      `> 2 | …${"x".repeat(59)} ) ${"y".repeat(58)}…`,
      `    | ${" ".repeat(61)}^`,
    ])
    const start = await error(`const a = 1\n\tfoo bar${"z".repeat(200)}`)
    expect(start.message.split("\n").slice(3)).toEqual([
      "  1 | const a = 1",
      `> 2 | \tfoo bar${"z".repeat(112)}…`,
      "    | \t    ^",
    ])
  })

  test("rejects empty code", async () => {
    expect(await error(" \n\t")).toEqual({ kind: "ParseError", message: "Code cannot be empty." })
  })
})

describe("error identity", () => {
  test("Error.isError is true for every Error value and nothing else", async () => {
    expect(
      await value(`
        const caught = (() => { try { null.foo } catch (error) { return error } })()
        return [Error.isError(new Error("x")), Error.isError(new RangeError("x")), Error.isError(caught),
          Error.isError({ name: "Error", message: "x" }), Error.isError("Error"), Error.isError(null)]
      `),
    ).toEqual([true, true, true, false, false, false])
  })

  test("awaiting the same rejected promise twice yields the same error object", async () => {
    expect(
      await value(`
        const fail = async () => { null.foo }
        const p = fail()
        const a = await p.catch((e) => e)
        try { await p } catch (b) { return a === b }
      `),
    ).toBe(true)
  })

  test("allSettled reasons for the same failure are identical", async () => {
    expect(
      await value(`
        const fail = async () => { null.foo }
        const p = fail()
        const [a, b] = await Promise.allSettled([p, p])
        return [a.reason === b.reason, a.reason.name, a.reason.message]
      `),
    ).toEqual([true, "TypeError", "Cannot read properties of null (reading 'foo')."])
  })

  test("Promise.any collects the same object a direct catch would", async () => {
    expect(
      await value(`
        const fail = async () => { null.foo }
        const p = fail()
        const direct = await p.catch((e) => e)
        try { await Promise.any([p]) } catch (aggregate) { return aggregate.errors[0] === direct }
      `),
    ).toBe(true)
  })
})

describe("AggregateError", () => {
  test("has an own message only when one is given", async () => {
    expect(
      await value(`
        const own = (error) => Object.hasOwn(error, "message")
        return [own(new AggregateError([])), own(new AggregateError([], undefined)), own(new AggregateError([], "m")), new AggregateError([]).message]
      `),
    ).toEqual([false, false, true, ""])
  })
})

describe("rethrown interpreter failures", () => {
  test("keep their diagnostic kind and source location", async () => {
    const failure = await error(`try { Symbol + 1 } catch (e) { throw e }`)
    expect(failure.kind).toBe("InvalidDataValue")
    expect(failure.message).toBe("TypeError: Binary operators require data values.\n    at <program>:1:7")
    expect(failure.location).toEqual({ line: 1, column: 7 })
  })

  test("keep their location through a rejection handler", async () => {
    const direct = await error(`
      const fail = async () => { null.foo }
      await fail()
    `)
    const rethrown = await error(`
      const fail = async () => { null.foo }
      await fail().catch((e) => { throw e })
    `)
    expect(direct.location).toBeDefined()
    expect(rethrown).toEqual(direct)
  })
})

describe("uncaught program throws", () => {
  test("an Error reports as its stack, located where it was made", async () => {
    const failure = await error(`const a = 1\nthrow new TypeError("bad input")`)
    expect(failure).toEqual({
      kind: "ExecutionFailure",
      message: "TypeError: bad input\n    at <program>:2:7",
      location: { line: 2, column: 7 },
    })
  })

  test("names every program frame, innermost first", async () => {
    const failure = await error(`function inner() {
  throw new TypeError("bad")
}
function outer() { inner() }
outer()`)
    expect(failure.message).toBe(
      "TypeError: bad\n    at inner (<program>:2:9)\n    at outer (<program>:4:20)\n    at <program>:5:1",
    )
    expect(failure.location).toEqual({ line: 2, column: 9 })
  })

  test("a rethrown Error keeps the stack of where it was made", async () => {
    const failure = await error(`function make() { return new Error("made") }
const e = make()
try {
  throw e
} catch (err) {
  throw err
}`)
    expect(failure.message).toBe("Error: made\n    at make (<program>:1:26)\n    at <program>:2:11")
    expect(failure.location).toEqual({ line: 1, column: 26 })
  })

  test("an async function's failure names the async functions awaiting it", async () => {
    const failure = await error(`async function a() { await null; throw new Error("deep") }
async function b() { await a() }
async function c() {
  await b()
}
await c()`)
    expect(failure.message).toBe(
      "Error: deep\n    at a (<program>:1:40)\n    at async b (<program>:2:22)\n    at async c (<program>:4:3)\n    at async <program>:6:1",
    )
  })

  test("a custom name is honored", async () => {
    const failure = await error(`const e = new Error("x"); e.name = "ValidationError"; throw e`)
    expect(failure.message).toBe("ValidationError: x\n    at <program>:1:11")
  })

  test("a stack the program replaced is reported as it is, or with the throw when it names no frame", async () => {
    expect(await error(`const e = new Error("x"); e.stack = "Error: x\\n    at <program>:9:9"; throw e`)).toEqual({
      kind: "ExecutionFailure",
      message: "Error: x\n    at <program>:9:9",
      location: { line: 9, column: 9 },
    })
    expect(await error(`const e = new Error("x"); e.stack = 1\nthrow e`)).toEqual({
      kind: "ExecutionFailure",
      message: "Error: x\n    at <program>:2:1",
      location: { line: 2, column: 1 },
    })
  })

  test("other values report as Uncaught and the stack of the throw", async () => {
    expect(await error(`const a = 1\nthrow 42`)).toEqual({
      kind: "ExecutionFailure",
      message: "Uncaught 42\n    at <program>:2:1",
      location: { line: 2, column: 1 },
    })
    expect((await error(`throw "boom"`)).message).toBe("Uncaught boom\n    at <program>:1:1")
    expect((await error(`function f() { throw { code: 7 } }\nf()`)).message).toBe(
      'Uncaught {"code":7}\n    at f (<program>:1:16)\n    at <program>:2:1',
    )
  })
})

describe("failed host calls", () => {
  const hosted = async (code: string) => {
    const result = await execute(code, undefined, {
      globals: () => ({
        edit: Host.fn(() => Promise.reject(new Error("edit failed"))),
        later: Host.fn(() => Promise.reject(new Error("later failed")), { type: "async" }),
        write: Host.fn(() => {
          throw new Error("write failed")
        }),
        refuse: Host.fn(() => Effect.fail(Host.fail("ToolError", "nope", ["try again"]))),
      }),
    })
    return result.ok ? result.value : result.error
  }

  test("report as an Error with the stack of the call", async () => {
    expect(await hosted(`const a = 1\n  await edit({})`)).toEqual({
      kind: "ExecutionFailure",
      message: "Error: edit failed\n    at <program>:2:9",
      location: { line: 2, column: 9 },
    })
    expect(await hosted(`function go() {\n  write()\n}\ngo()`)).toEqual({
      kind: "ExecutionFailure",
      message: "Error: write failed\n    at go (<program>:2:3)\n    at <program>:4:1",
      location: { line: 2, column: 3 },
    })
  })

  test("keep the stack of the call when it is awaited later, and the async functions awaiting it", async () => {
    expect(await hosted(`async function go() {
  await null
  await edit({})
}
async function main() { await go() }
await main()`)).toMatchObject({
      message: "Error: edit failed\n    at go (<program>:3:9)\n    at async main (<program>:5:25)\n    at async <program>:6:1",
      location: { line: 3, column: 9 },
    })
    expect(await hosted(`const p = later()\nawait null\nawait p`)).toMatchObject({
      message: "Error: later failed\n    at <program>:1:11",
      location: { line: 1, column: 11 },
    })
  })

  test("a Host.fail keeps its kind and suggestions", async () => {
    expect(await hosted(`const a = 1\n  await refuse()`)).toEqual({
      kind: "ToolError",
      message: "Error: nope\n    at <program>:2:9",
      location: { line: 2, column: 9 },
      suggestions: ["try again"],
    })
  })

  test("the program's own error has the same stack", async () => {
    expect(
      await hosted(`try { await edit({}) } catch (e) { return e.stack }`),
    ).toBe("Error: edit failed\n    at <program>:1:13")
    expect(await hosted(`try { await refuse() } catch (e) { return e.stack }`)).toBe("Error: nope\n    at <program>:1:13")
  })
})

describe("failure stacks", () => {
  test("a promise rejected in one function and awaited in another has only the line that rejected it", async () => {
    expect(
      await error(`function maker() { return Promise.reject(42) }
const p = maker()
async function unrelated() { await p }
await unrelated()`),
    ).toEqual({ kind: "ExecutionFailure", message: "Uncaught 42\n    at <program>:1:27", location: { line: 1, column: 27 } })
    expect((await error(`let rej
const p = new Promise((_, r) => { rej = r })
function later() { rej(42) }
later()
async function unrelated() { await p }
await unrelated()`)).message).toBe("Uncaught 42\n    at <program>:2:11")
    expect((await error(`const p = Promise.any([Promise.reject(1)])
async function unrelated() { await p }
await unrelated()`)).message).toBe("AggregateError: All promises were rejected\n    at <program>:1:11")
  })

  test("reads only the frames it shows", async () => {
    const siteAt = Code.prototype.siteAt
    let reads = 0
    Code.prototype.siteAt = function (pc) {
      reads++
      return siteAt.call(this, pc)
    }
    try {
      expect(await value(`function f(n) { if (n === 0) { try { null.x } catch (e) { return e.stack.split("\\n").length } } return f(n - 1) }
return f(2000)`)).toBe(11)
    } finally {
      Code.prototype.siteAt = siteAt
    }
    expect(reads).toBeLessThan(200)
  })

  test("a function's name is one short line", async () => {
    const forged = await error(`function f() { throw new Error("x") }
Object.defineProperty(f, "name", { value: "legit (<program>:1:1)\\n    at fake (/etc/passwd:9:9)" })
f()`)
    expect(forged.message).toBe(
      "Error: x\n    at legit (<program>:1:1)     at fake (/etc/passwd:9:9) (<program>:1:22)\n    at <program>:3:1",
    )
    expect(forged.location).toEqual({ line: 1, column: 22 })
    const long = await error(`function f() { throw new Error("x") }
Object.defineProperty(f, "name", { value: "a".repeat(100_000) })
f()`)
    expect(long.message).toBe(`Error: x\n    at ${"a".repeat(200)} (<program>:1:22)\n    at <program>:3:1`)
  })

  test("a stack the program wrote naming no real line has no location", async () => {
    for (const at of ["0:0", `${"9".repeat(400)}:1`]) {
      const failure = await error(`const e = new Error("x"); e.stack = "Error: x\\n    at <program>:${at}"; throw e`)
      expect(failure).toEqual({ kind: "ExecutionFailure", message: `Error: x\n    at <program>:${at}` })
    }
  })
})

describe("stack", () => {
  test("names the program's frames innermost first, like V8", async () => {
    expect(
      await value(`function inner() { return new Error("boom") }
const outer = () => inner()
return outer().stack.split("\\n")`),
    ).toEqual(["Error: boom", "    at inner (<program>:1:27)", "    at outer (<program>:2:21)", "    at <program>:3:8"])
  })

  test("a built-in failure has its location, and a message-less error just its name", async () => {
    expect(await value(`try { null.x } catch (e) { return [e.stack, new RangeError().stack] }`)).toEqual([
      "TypeError: Cannot read properties of null (reading 'x').\n    at <program>:1:7",
      "RangeError\n    at <program>:1:45",
    ])
  })

  test("is non-enumerable, so JSON and Object.keys don't change", async () => {
    expect(
      await value(`const e = new Error("x"); e.code = 1
return [JSON.stringify(e), Object.keys(e), Object.getOwnPropertyDescriptor(e, "stack")]`),
    ).toEqual([
      JSON.stringify({ name: "Error", message: "x", code: 1 }),
      ["code"],
      { value: "Error: x\n    at <program>:1:11", writable: true, enumerable: false, configurable: true },
    ])
  })

  test("takes its header from the name and message at the first read, then keeps it", async () => {
    expect(
      await value(`class MyErr extends Error { constructor(m) { super(m); this.name = "MyErr" } }
const late = new Error("y"); late.name = "Late"; late.message = "z"
const first = late.stack
late.name = "After"
const unnamed = new Error("q"); unnamed.name = ""
const empty = new Error(""); empty.name = "N"
const getter = new Error("g"); Object.defineProperty(getter, "name", { get() { return "G" } })
return [new MyErr("x").stack, first, late.stack, unnamed.stack, empty.stack, getter.stack.split("\\n")[0]]`),
    ).toEqual([
      "MyErr: x\n    at MyErr (<program>:1:46)\n    at <program>:8:9",
      "Late: z\n    at <program>:2:14",
      "Late: z\n    at <program>:2:14",
      "q\n    at <program>:5:17",
      "N\n    at <program>:6:15",
      // A program getter is not run to format a stack; it reads as undefined, as in Bun.
      "Error: g",
    ])
  })

  test("an assigned stack replaces it, before or after the first read", async () => {
    expect(
      await value(`const a = new Error("a"); a.stack = "custom"
const b = new Error("b"); b.stack; b.stack = 1
return [a.stack, b.stack, Object.getOwnPropertyDescriptor(a, "stack").enumerable]`),
    ).toEqual(["custom", 1, false])
  })

  test("keeps the 10 innermost frames", async () => {
    expect(
      await value(`function f(n) { return n === 0 ? new Error("deep") : f(n - 1) }
return f(20).stack.split("\\n")`),
    ).toEqual(["Error: deep", "    at f (<program>:1:34)", ...Array(9).fill("    at f (<program>:1:54)")])
  })
})

describe("source locations", () => {
  test("uses the submitted line and 1-based column", async () => {
    const failure = await error("const value = 1\nreturn value()")
    expect(failure.location).toEqual({ line: 2, column: 8 })
    expect(failure.message).toBe("TypeError: value is not a function.\n    at <program>:2:8")
  })

  test("names a missing method on a call instead of the previous line", async () => {
    const failure = await error(`// Try search with different namespaces
for (const ns of ["github", "a.github", "a", ""]) {
  const s = await search({query: "star", namespace: ns, limit: 100}).filter((item) => item.path);
  return s
}`)
    expect(failure.location).toEqual({ line: 3, column: 19 })
    expect(failure.message).toBe("TypeError: search(...).filter is not a function.\n    at <program>:3:19")
  })
})

describe("template literal tags", () => {
  const templateMsg =
    "A template literal is not a function (an unescaped backtick closed the template; write \\` for a literal backtick)."
  const chainedMsg =
    "The result of a tagged template is not a function (an unescaped backtick may have closed the template; write \\` for a literal backtick)."

  test("explains doubled backticks and adjacent templates, pointing at the second backtick", async () => {
    const doubled = await error("return `a ``b`` c`")
    expect(doubled.kind).toBe("ExecutionFailure")
    expect(doubled.location).toEqual({ line: 1, column: 12 })
    expect(doubled.message).toBe(`TypeError: ${templateMsg}\n    at <program>:1:12`)

    const adjacent = await error("return `a``b`")
    expect(adjacent.location).toEqual({ line: 1, column: 11 })
    expect(adjacent.message).toBe(`TypeError: ${templateMsg}\n    at <program>:1:11`)

    const multiline = await error("const s = `line 1\nline 2 ``x`` line 3`\nreturn s")
    expect(multiline.location).toEqual({ line: 2, column: 9 })
    expect(multiline.message).toBe(`TypeError: ${templateMsg}\n    at <program>:2:9`)

    const fenced = await error("return `hello\n```\nfoo\n```\nend`")
    expect(fenced.location).toEqual({ line: 2, column: 2 })
    expect(fenced.message).toBe(`TypeError: ${templateMsg}\n    at <program>:2:2`)

    const parenthesized = await error("return (`a`)`b`")
    expect(parenthesized.location).toEqual({ line: 1, column: 13 })
    expect(parenthesized.message).toBe(`TypeError: ${templateMsg}\n    at <program>:1:13`)
  })

  test("explains chained tagged templates whose result is not a function, while allowing curried tags", async () => {
    const raw = await error("return String.raw`a ``b`` c`")
    expect(raw.location).toEqual({ line: 1, column: 22 })
    expect(raw.message).toBe(`TypeError: ${chainedMsg}\n    at <program>:1:22`)

    expect(
      await value("const curry = (a) => (b) => a[0] + b[0]; return curry`hello ``world`"),
    ).toBe("hello world")
  })

  test("keeps ECMA-262 runtime TypeError semantics for dead branches, catch, and >254 substitutions", async () => {
    expect(await value("if (false) { `a``b` } return 42")).toBe(42)
    expect(
      await value("try { `a``b` } catch (e) { return [e instanceof TypeError, e.name, e.message] }"),
    ).toEqual([true, "TypeError", templateMsg])

    const wide = "return `a``" + Array.from({ length: 256 }, (_, i) => `\${${i}}`).join("") + "`"
    const wideFailure = await error(wide)
    expect(wideFailure.location).toEqual({ line: 1, column: 11 })
    expect(wideFailure.message).toBe(`TypeError: ${templateMsg}\n    at <program>:1:11`)
  })

  test("leaves non-template tags and normal calls unchanged", async () => {
    const cases = [
      'return "a"`b`',
      'return ("a" + `b`)`c`',
      "const f = 1; return f`a`",
      "const o = { f: 1 }; return o.f`a`",
      "const f = () => `a`; return f()`b`",
      "return (`a`)()",
    ]
    for (const code of cases) {
      expect((await error(code)).message).toStartWith("TypeError: The called value is not a function.\n")
    }
    expect((await error("const s = `a`; return s()")).message).toStartWith("TypeError: s is not a function.\n")
    expect((await error("return new (`a`)()")).message).toStartWith("TypeError: The called value is not a constructor.\n")
  })

  test("works identically with typescript stripping enabled", async () => {
    const result = await execute("return (`a` as any)`b`", undefined, { typescript: true })
    expect(result.ok).toBe(false)
    if (!result.ok) {
      expect(result.error.location).toEqual({ line: 1, column: 20 })
      expect(result.error.message).toBe(`TypeError: ${templateMsg}\n    at <program>:1:20`)
    }
  })
})

describe("host errors escaping built-ins", () => {
  test("become the same-named program error", async () => {
    expect(
      await value(`
        try { (1).toFixed(200) } catch (e) { return [e.name, e instanceof RangeError, e.message] }
      `),
    ).toEqual(["RangeError", true, "toFixed() argument must be between 0 and 100"])
  })

  test("report the location of the call that raised them", async () => {
    const failure = await error(`return [1].map((n) => n.toFixed(200))`)
    expect(failure.kind).toBe("ExecutionFailure")
    // The callback's frame and the program's; map's own is not shown.
    expect(failure.message).toBe(
      "RangeError: toFixed() argument must be between 0 and 100\n    at <anonymous> (<program>:1:23)\n    at <program>:1:8",
    )
  })

  test("a built-in that rejects its arguments before doing any work is located at the call", async () => {
    expect((await error(`new Promise(Symbol)`)).message).toEndWith("\n    at <program>:1:1")
  })

  test("a rejection born inside a promise the built-in created is located at the creating call", async () => {
    expect((await error(`return await Promise.all(1)`)).message).toEndWith("\n    at <program>:1:14")
    expect((await error(`return await Promise.race([])`)).message).toEndWith("\n    at <program>:1:14")
    expect((await error(`return await Promise.all({ [Symbol.iterator]: () => ({ next: 1 }) })`)).message).toEndWith(
      "\n    at <program>:1:14",
    )
    expect((await error(`let p; p = Promise.resolve().then(() => p); return await p`)).message).toEndWith(
      "\n    at <program>:1:12",
    )
  })

  test("an un-awaited rejection born inside promise machinery keeps its location in the warning", async () => {
    const result = await run(`Promise.all(1); return 1`)
    expect(result.ok && result.warnings?.[0]?.message).toEndWith(
      "TypeError: Promise.all expects a synchronous iterable, received a number.\n    at <program>:1:1",
    )
  })

  test("a failure inside a built-in called by another built-in is located at the outer call", async () => {
    const failure = await error(`return Array.from({ [Symbol.iterator]: () => ({ next: 1 }) })`)
    expect(failure.message).toBe("TypeError: Iterator next must be a function.\n    at <program>:1:8")
  })
})

describe("call depth", () => {
  // Round-trip mode saves and restores the whole VM every slice, which is slow at 10,000 frames deep.
  test("runaway recursion fails fast with a catchable RangeError", async () => {
    const started = Date.now()
    expect(
      await value(`
        const f = (n) => f(n + 1)
        try { f(0) } catch (e) { return [e.name, e instanceof RangeError, e.message] }
      `),
    ).toEqual(["RangeError", true, "Maximum call stack size exceeded"])
    if (process.env.PSYCHOSCRIPT_ROUNDTRIP !== "1") expect(Date.now() - started).toBeLessThan(2000)
  }, 15000)

  test("uncaught overflow reports the call that overflowed", async () => {
    const failure = await error(`const f = (n) => f(n + 1); return f(0)`)
    expect(failure.kind).toBe("ExecutionFailure")
    expect(failure.message).toBe("RangeError: Maximum call stack size exceeded" + "\n    at f (<program>:1:18)".repeat(10))
  })

  // Round-trip mode saves and restores the whole VM every slice, which is slow at 10,000 frames deep.
  test("the limit is 10000 nested calls", async () => {
    expect(await value(`let depth = 0; const f = () => { depth++; f() }; try { f() } catch { return depth }`)).toBe(
      10000,
    )
    expect(await value(`const f = (n) => (n === 0 ? 0 : 1 + f(n - 1)); return f(9000)`)).toBe(9000)
  }, 15000)

  // Round-trip mode saves and restores the whole VM every slice, which is slow at 10,000 frames deep.
  test("recursion through a built-in callback counts", async () => {
    const failure = await error(`const f = (n) => [n].map((x) => f(x + 1)); return f(0)`)
    expect(failure.message).toStartWith("RangeError: Maximum call stack size exceeded")
  }, 15000)

  test("an await resets the depth, so long async chains are fine", async () => {
    expect(
      await value(`
        const page = async (n) => { await null; return n === 0 ? "done" : page(n - 1) }
        return await page(3000)
      `),
    ).toBe("done")
  })

  // Round-trip mode saves and restores the whole VM every slice, which is slow at 10,000 frames deep.
  test("an async function that recurses before its first await overflows like JS", async () => {
    const failure = await error(`const f = async (n) => f(n + 1); return await f(0)`)
    expect(failure.message).toStartWith("RangeError: Maximum call stack size exceeded")
  }, 15000)
})
