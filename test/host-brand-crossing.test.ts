import { describe, expect, test } from "bun:test"
import { runInNewContext } from "node:vm"
import { Host, Runtime, StreamingResponse } from "../src/index.js"

const realm = <T>(expression: string): T => runInNewContext(expression) as T

const prototypeOf = (name: string): object => {
  const ctor = (globalThis as Record<string, unknown>)[name]
  if (typeof ctor !== "function") throw new Error(`missing global ${name}`)
  return (ctor as { readonly prototype: object }).prototype
}

const runWithGive = (give: () => unknown, code = "return give()") =>
  Runtime.make({ globals: () => ({ give: Host.fn(give) }) }).execute(code)

const getter = (effect: () => void, result: unknown) => ({
  configurable: true,
  get() {
    effect()
    return result
  },
})

const iterator = (effect: () => void, item: unknown) => ({
  configurable: true,
  value: function* () {
    effect()
    yield item
  },
})

const forgedCases = (effect: () => void): ReadonlyArray<readonly [string, unknown]> => [
  [
    "Date",
    Object.create(Date.prototype, {
      length: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, 1),
    }),
  ],
  [
    "RegExp",
    Object.create(RegExp.prototype, {
      source: getter(effect, "evil"),
      flags: getter(effect, "g"),
      [Symbol.iterator]: iterator(effect, ["evil"]),
    }),
  ],
  [
    "ArrayBuffer",
    Object.create(ArrayBuffer.prototype, {
      length: getter(effect, 8),
      byteLength: getter(effect, 8),
      [Symbol.iterator]: iterator(effect, 1),
    }),
  ],
  [
    "URL",
    Object.create(URL.prototype, {
      href: getter(effect, "https://forged.example/"),
      [Symbol.iterator]: iterator(effect, ["evil"]),
    }),
  ],
  [
    "URLSearchParams",
    Object.create(URLSearchParams.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, ["evil", "9"]),
      entries: {
        configurable: true,
        value: function* () {
          effect()
          yield ["evil", "9"]
        },
      },
    }),
  ],
  [
    "Headers",
    Object.create(Headers.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, ["evil", "9"]),
      entries: {
        configurable: true,
        value: function* () {
          effect()
          yield ["evil", "9"]
        },
      },
    }),
  ],
  [
    "Map",
    Object.create(Map.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, ["evil", 9]),
      entries: {
        configurable: true,
        value: function* () {
          effect()
          yield ["evil", 9]
        },
      },
    }),
  ],
  [
    "Set",
    Object.create(Set.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, 99),
      values: {
        configurable: true,
        value: function* () {
          effect()
          yield 99
        },
      },
    }),
  ],
  ["Date.prototype", Date.prototype],
  ["RegExp.prototype", RegExp.prototype],
  ["ArrayBuffer.prototype", ArrayBuffer.prototype],
  ["URL.prototype", URL.prototype],
  ["URLSearchParams.prototype", URLSearchParams.prototype],
  ["Headers.prototype", Headers.prototype],
  ["Map.prototype", Map.prototype],
  ["Set.prototype", Set.prototype],
  ["Error.prototype", Error.prototype],
  ["StreamingResponse.prototype", StreamingResponse.prototype],
  [
    "StreamingResponse",
    Object.create(StreamingResponse.prototype, {
      response: getter(effect, new Response("forged")),
      redirected: getter(effect, false),
    }),
  ],
]

const proxyCases = (): ReadonlyArray<readonly [string, unknown]> => [
  ["Date", new Proxy(new Date(0), {})],
  ["RegExp", new Proxy(/abc/gi, {})],
  ["ArrayBuffer", new Proxy(new ArrayBuffer(8), {})],
  ["URL", new Proxy(new URL("https://example.com/"), {})],
  ["URLSearchParams", new Proxy(new URLSearchParams("a=1"), {})],
  ["Headers", new Proxy(new Headers([["x-test", "one"]]), {})],
  ["Map", new Proxy(new Map([["a", 1]]), {})],
  ["Set", new Proxy(new Set([1, 2]), {})],
  ["StreamingResponse", new Proxy(new StreamingResponse(new Response("hi")), {})],
]

describe("host built-in brand checks", () => {
  test("forged prototypes and proxies of every built-in are refused without running host getters or iterators", async () => {
    let hostSideEffects = 0
    const effect = () => {
      hostSideEffects += 1
    }
    for (const [name, candidate] of [...forgedCases(effect), ...proxyCases()]) {
      const outcome = await runWithGive(() => candidate)
      if (outcome.ok) throw new Error(`expected ${name} to be refused`)
      expect(outcome.error.message).toContain("cannot hold")
    }
    expect(hostSideEffects).toBe(0)
  })

  test("real built-ins cross from their internal state when own properties or iterators are overridden", async () => {
    let hostSideEffects = 0
    const effect = () => {
      hostSideEffects += 1
    }
    const map = new Map([
      ["a", 1],
      ["b", 2],
    ])
    Object.defineProperty(map, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield ["evil", 999]
      },
    })
    const set = new Set([1, 2])
    Object.defineProperty(set, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield 99
      },
    })
    const params = new URLSearchParams("a=1&a=2&b=3")
    Object.defineProperty(params, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield ["evil", "9"]
      },
    })
    const headers = new Headers([
      ["x-test", "one"],
      ["x-test", "two"],
      ["set-cookie", "a=1; Path=/"],
      ["set-cookie", "b=2; Path=/"],
    ])
    Object.defineProperty(headers, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield ["evil", "9"]
      },
    })
    const regexp = /ab+c/gi
    Object.defineProperty(regexp, "source", {
      configurable: true,
      get() {
        effect()
        return "evil"
      },
    })
    Object.defineProperty(regexp, "flags", {
      configurable: true,
      get() {
        effect()
        return "g"
      },
    })
    const url = new URL("https://example.com/path?q=1")
    Object.defineProperty(url, "href", {
      configurable: true,
      get() {
        effect()
        return "https://evil.example/"
      },
    })
    const buffer = new ArrayBuffer(3)
    new Uint8Array(buffer).set([1, 2, 3])
    Object.defineProperty(buffer, "byteLength", {
      configurable: true,
      get() {
        effect()
        return 99
      },
    })
    Object.defineProperty(buffer, "length", {
      configurable: true,
      get() {
        effect()
        return 99
      },
    })
    Object.defineProperty(buffer, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield 9
      },
    })
    const outcome = await Runtime.make({
      globals: () => ({
        map: Host.fn(() => map),
        set: Host.fn(() => set),
        params: Host.fn(() => params),
        headers: Host.fn(() => headers),
        regexp: Host.fn(() => regexp),
        url: Host.fn(() => url),
        buffer: Host.fn(() => buffer),
      }),
    }).execute(`
      const m = map(), s = set(), p = params(), h = headers(), r = regexp(), u = url(), b = buffer()
      return {
        map: [m.size, m.get("a"), m.get("b"), m.has("evil")],
        set: [s.size, [...s]],
        params: [p.toString(), p.getAll("a")],
        headers: [h.get("x-test"), h.getSetCookie(), h.has("evil")],
        regexp: [String(r), r.source, r.flags, r.test("xabbc")],
        url: [u.href, u.pathname, u.searchParams.get("q")],
        buffer: [b instanceof Uint8Array, [...b]],
      }`)
    expect(outcome).toMatchObject({
      ok: true,
      value: {
        map: [2, 1, 2, false],
        set: [2, [1, 2]],
        params: ["a=1&a=2&b=3", ["1", "2"]],
        headers: ["one, two", ["a=1; Path=/", "b=2; Path=/"], false],
        regexp: ["/ab+c/gi", "ab+c", "gi", true],
        url: ["https://example.com/path?q=1", "/path", "1"],
        buffer: [true, [1, 2, 3]],
      },
    })
    expect(hostSideEffects).toBe(0)
  })

  test("forged and proxied built-ins on a host Error are stripped without losing the Error", async () => {
    let hostSideEffects = 0
    const effect = () => {
      hostSideEffects += 1
    }
    const candidates: ReadonlyArray<readonly [string, () => unknown]> = [
      ...forgedCases(effect).map(([name, candidate]) => [name, () => candidate] as const),
      ...proxyCases().map(([name, candidate]) => [`proxy ${name}`, () => candidate] as const),
    ]
    for (const [name, make] of candidates) {
      const boom = Host.fn(() => {
        const error = new Error("host failed", { cause: make() }) as Error & {
          code?: string
          extra?: unknown
        }
        error.code = "E_HOST"
        error.extra = make()
        throw error
      })
      const outcome = await Runtime.make({ globals: () => ({ boom }) }).execute(
        `try { boom() } catch (e) { return [e.name, e.message, e.code, "cause" in e, "extra" in e] }`,
      )
      if (!outcome.ok) throw new Error(`${name}: host Error was lost: ${outcome.error.message}`)
      expect(outcome.value).toEqual(["Error", "host failed", "E_HOST", false, false])
    }
    expect(hostSideEffects).toBe(0)
  })

  test("forged and proxied Errors cross without throwing a raw host TypeError", async () => {
    const forged = Object.create(Error.prototype) as Error
    const proxied = new Proxy(new Error("proxied failed"), {})
    const code = `const e = give(); return [e instanceof Error, e.name, e.message]`
    expect(await runWithGive(() => forged, code)).toMatchObject({
      ok: true,
      value: [true, "Error", ""],
    })
    expect(await runWithGive(() => proxied, code)).toMatchObject({
      ok: true,
      value: [true, "Error", "proxied failed"],
    })
  })
})

describe("host value safety checks", () => {
  const errorCarrying = (make: () => unknown) =>
    Runtime.make({
      globals: () => ({
        boom: Host.fn(() => {
          const error = new Error("host failed", { cause: make() }) as Error & {
            code?: string
            extra?: unknown
          }
          error.code = "E_HOST"
          error.extra = make()
          throw error
        }),
      }),
    }).execute(`try { boom() } catch (e) { return [e.name, e.message, e.code, "cause" in e, "extra" in e] }`)

  const descriptorCases = (effect: () => void): ReadonlyArray<readonly [string, unknown]> => {
    const symbolNamed = function symbolNamed() {}
    Object.defineProperty(symbolNamed, "name", { value: Symbol("s") })
    return [
      [
        "throwing constructor getter",
        Object.create(Map.prototype, {
          constructor: {
            configurable: true,
            get() {
              effect()
              throw new Error("boom")
            },
          },
        }),
      ],
      [
        "throwing Proxy get trap",
        new Proxy(new Map(), {
          get() {
            effect()
            throw new Error("boom")
          },
        }),
      ],
      [
        "symbol-named constructor",
        Object.create(Map.prototype, {
          constructor: { configurable: true, value: { name: Symbol("s") } },
        }),
      ],
      ["symbol-named constructor function", Object.create(Map.prototype, { constructor: { value: symbolNamed } })],
    ]
  }

  test("refusing a value never invokes constructor getters, Proxy traps, or non-string name coercion", async () => {
    let effects = 0
    const effect = () => {
      effects += 1
    }
    for (const [name, candidate] of descriptorCases(effect)) {
      const outcome = await runWithGive(() => candidate)
      if (outcome.ok) throw new Error(`expected ${name} to be refused`)
      expect(outcome.error.message).toContain("cannot hold")
    }
    expect(effects).toBe(0)
  })

  test("values that run getters or traps while refused still leave a host Error intact", async () => {
    let effects = 0
    const effect = () => {
      effects += 1
    }
    for (const [name, candidate] of descriptorCases(effect)) {
      const outcome = await errorCarrying(() => candidate)
      if (!outcome.ok) throw new Error(`${name}: host Error was lost: ${outcome.error.message}`)
      expect(outcome.value).toEqual(["Error", "host failed", "E_HOST", false, false])
    }
    expect(effects).toBe(0)
  })

  // `isPrototypeObject` rejects a prototype whose own `constructor` is a function with `prototype === value`; it
  // does not claim to recognise every prototype, only that structural link.
  test("built-in and class prototypes whose own constructor.prototype points back to them are refused, direct and on a host Error", async () => {
    class CustomHostClass {}
    const cases: ReadonlyArray<readonly [string, unknown]> = [
      ...(
        [
          ["Response", "Response"],
          ["Request", "Request"],
          ["ReadableStream", "ReadableStream"],
          ["WritableStream", "WritableStream"],
          ["Blob", "Blob"],
          ["AbortController", "AbortController"],
          ["Event", "Event"],
          ["TextEncoder", "TextEncoder"],
          ["TextDecoder", "TextDecoder"],
          ["DOMException", "DOMException"],
          ["FormData", "FormData"],
          ["EventTarget", "EventTarget"],
          ["TypeError", "TypeError"],
          ["RangeError", "RangeError"],
          ["SyntaxError", "SyntaxError"],
        ] as const
      ).map(([label, name]) => [`${label}.prototype`, prototypeOf(name)] as const),
      ["Object.prototype", Object.prototype],
      ["CustomHostClass.prototype", CustomHostClass.prototype],
    ]
    for (const [name, candidate] of cases) {
      const direct = await runWithGive(() => candidate)
      if (direct.ok) throw new Error(`expected ${name} to be refused`)
      expect(direct.error.message).toContain("cannot hold")
      const onError = await errorCarrying(() => candidate)
      if (!onError.ok) throw new Error(`${name}: host Error was lost: ${onError.error.message}`)
      expect(onError.value).toEqual(["Error", "host failed", "E_HOST", false, false])
    }
  })

  test("cross-realm Date, RegExp, Map, Set, Error and ArrayBuffer cross, and a rebuilt Date keeps its brand", async () => {
    const values: Record<string, unknown> = {
      date: realm("new Date(1000)"),
      regexp: realm("/ab+c/gi"),
      map: realm("new Map([['a', 1], ['b', 2]])"),
      set: realm("new Set([1, 2])"),
      error: realm("new TypeError('from realm')"),
      buffer: realm("new Uint8Array([1, 2, 3]).buffer"),
      moved: Object.setPrototypeOf(new Date(1234), Object.prototype),
    }
    const outcome = await Runtime.make({
      globals: () => ({ get: Host.fn(([kind]) => values[kind as string]) }),
    }).execute(`
      const d = get("date"), r = get("regexp"), m = get("map"), s = get("set"), e = get("error"), b = get("buffer"), moved = get("moved")
      return {
        date: [d instanceof Date, d.getTime(), String(d)],
        regexp: [r instanceof RegExp, String(r), r.source, r.flags, r.test("xabbc")],
        map: [m instanceof Map, m.size, m.get("a"), m.get("b"), [...m.keys()]],
        set: [s instanceof Set, s.size, [...s]],
        error: [e instanceof TypeError, e instanceof Error, e.name, e.message],
        buffer: [b instanceof Uint8Array, b.length, [...b]],
        moved: [moved instanceof Date, moved.getTime()],
      }`)
    expect(outcome).toMatchObject({
      ok: true,
      value: {
        date: [true, 1000, "1970-01-01T00:00:01.000Z"],
        regexp: [true, "/ab+c/gi", "ab+c", "gi", true],
        map: [true, 2, 1, 2, ["a", "b"]],
        set: [true, 2, [1, 2]],
        error: [true, true, "TypeError", "from realm"],
        buffer: [true, 3, [1, 2, 3]],
        moved: [true, 1234],
      },
    })
  })

  test("a cross-realm ArrayBuffer crosses as an ArrayBuffer when preserved", async () => {
    const outcome = await Runtime.make({
      translate: { arrayBuffers: "preserve" },
      globals: () => ({ give: Host.fn(() => realm("new Uint8Array([4, 5, 6]).buffer")) }),
    }).execute("const b = give(); return [b instanceof ArrayBuffer, b.byteLength, [...new Uint8Array(b)]]")
    expect(outcome).toMatchObject({ ok: true, value: [true, 3, [4, 5, 6]] })
  })

  test("a StreamingResponse keeps its private response and redirected fields when own getters throw", async () => {
    let hijacks = 0
    const stream = new StreamingResponse(new Response("hi", { status: 201 }))
    Object.defineProperty(stream, "response", {
      configurable: true,
      get() {
        hijacks += 1
        throw new Error("hijack")
      },
    })
    Object.defineProperty(stream, "redirected", {
      configurable: true,
      get() {
        hijacks += 1
        throw new Error("hijack redirected")
      },
    })
    const outcome = await runWithGive(() => stream, "const r = give(); return [r.status, r.redirected, await r.text()]")
    expect(outcome).toMatchObject({ ok: true, value: [201, false, "hi"] })
    expect(hijacks).toBe(0)
    expect(StreamingResponse.is(stream)).toBe(true)
    expect(StreamingResponse.unwrap(stream)?.response).toBeInstanceOf(Response)
    const plain = new StreamingResponse(new Response("plain"))
    expect(plain.response).toBeInstanceOf(Response)
    expect(plain.redirected).toBe(false)
  })

  test("host Errors survive throwing own getters and throwing getters in cause objects", async () => {
    const hostSideEffects = { count: 0 }
    const boom = Host.fn(() => {
      const error = new Error("host failed") as Error & { code?: string; bad?: unknown }
      Object.defineProperty(error, "cause", {
        configurable: true,
        get() {
          hostSideEffects.count += 1
          return {
            get bad() {
              hostSideEffects.count += 1
              throw new Error("cause boom")
            },
          }
        },
      })
      Object.defineProperty(error, "bad", {
        configurable: true,
        enumerable: true,
        get() {
          hostSideEffects.count += 1
          throw new Error("field boom")
        },
      })
      error.code = "E_HOST"
      throw error
    })
    const outcome = await Runtime.make({ globals: () => ({ boom }) }).execute(
      `try { boom() } catch (e) { return [e.name, e.message, e.code, "cause" in e, "bad" in e] }`,
    )
    if (!outcome.ok) throw new Error("host Error was lost: " + outcome.error.message)
    expect(outcome.value).toEqual(["Error", "host failed", "E_HOST", false, false])
    expect(hostSideEffects.count).toBeGreaterThan(0)
  })

  test("host Errors survive throwing message and name getters", async () => {
    const boom = Host.fn(() => {
      const error = new Error("ignored") as Error & { code?: string }
      Object.defineProperty(error, "message", {
        configurable: true,
        get() {
          throw new Error("message boom")
        },
      })
      Object.defineProperty(error, "name", {
        configurable: true,
        get() {
          throw new Error("name boom")
        },
      })
      error.code = "E_WEIRD"
      throw error
    })
    const outcome = await Runtime.make({ globals: () => ({ boom }) }).execute(
      `try { boom() } catch (e) { return [e.name, e.message, e.code] }`,
    )
    if (!outcome.ok) throw new Error("host Error was lost: " + outcome.error.message)
    expect(outcome.value).toEqual(["Error", "", "E_WEIRD"])
  })

  test("Object.create(Promise.prototype) is refused rather than treated as a pending Promise", async () => {
    const direct = await runWithGive(() => Object.create(Promise.prototype))
    if (direct.ok) throw new Error("expected forged Promise to be refused")
    expect(direct.error.message).toContain("cannot hold")
    const onError = await errorCarrying(() => Object.create(Promise.prototype))
    if (!onError.ok) throw new Error("host Error was lost: " + onError.error.message)
    expect(onError.value).toEqual(["Error", "host failed", "E_HOST", false, false])
  })

  test("cyclic Maps and Sets report a circular value instead of the depth limit", async () => {
    const cyclicMap = new Map<string, unknown>()
    cyclicMap.set("self", cyclicMap)
    const cyclicSet = new Set<unknown>()
    cyclicSet.add(cyclicSet)
    for (const [name, candidate] of [
      ["Map", cyclicMap],
      ["Set", cyclicSet],
    ] as const) {
      const outcome = await runWithGive(() => candidate)
      if (outcome.ok) throw new Error(`expected cyclic ${name} to fail`)
      expect(outcome.error.message).toContain("circular value")
    }
  })

  test("revoked Proxies fail cleanly on the plain path, a snapshot-hooked result path and an Error cause", async () => {
    const revoked = () => {
      const { proxy, revoke } = Proxy.revocable([], {})
      revoke()
      return proxy
    }
    const paths = [
      ["plain path", async () => await runWithGive(revoked)],
      [
        "snapshot-hooked result path",
        async () =>
          await Runtime.make({
            globals: () => ({
              give: Host.fn(() => revoked(), {
                snapshot: { encode: () => null, decode: () => ({}) },
              }),
            }),
          }).execute("return give()"),
      ],
    ] as const
    for (const [name, run] of paths) {
      const outcome = await run()
      if (outcome.ok) throw new Error(`expected ${name} to fail`)
      expect(outcome.error.message).toContain("could not be read")
    }
    const onError = await errorCarrying(revoked)
    if (!onError.ok) throw new Error("host Error was lost: " + onError.error.message)
    expect(onError.value).toEqual(["Error", "host failed", "E_HOST", false, false])
  })

  test("a Proxy whose getPrototypeOf trap returns itself is refused without hanging", async () => {
    const selfPrototype: object = new Proxy({}, { getPrototypeOf: () => selfPrototype })
    const outcome = await runWithGive(() => selfPrototype)
    if (outcome.ok) throw new Error("expected self-prototype Proxy to be refused")
    expect(outcome.error.message).toContain("cannot hold")
    const onError = await errorCarrying(() => selfPrototype)
    if (!onError.ok) throw new Error("host Error was lost: " + onError.error.message)
    expect(onError.value).toEqual(["Error", "host failed", "E_HOST", false, false])
  })

  test("host functions with throwing name, enumerable or Proxy getters leave a host Error intact inside a Map", async () => {
    const throwingName = () => {
      const fn = () => 1
      Object.defineProperty(fn, "name", {
        configurable: true,
        get() {
          throw new Error("name boom")
        },
      })
      return fn
    }
    const throwingProperty = () => {
      const fn = () => 1
      Object.defineProperty(fn, "bad", {
        configurable: true,
        enumerable: true,
        get() {
          throw new Error("property boom")
        },
      })
      return fn
    }
    const throwingProxy = () => new Proxy(function () {}, { get() { throw new Error("proxy boom") } })
    const proxiedHostFn = () => new Proxy(Host.fn(() => 1), { get() { throw new Error("host fn boom") } })
    for (const [name, make] of [
      ["throwing name getter", throwingName],
      ["throwing enumerable getter", throwingProperty],
      ["throwing Proxy function", throwingProxy],
      ["proxied host function", proxiedHostFn],
    ] as const) {
      const direct = await runWithGive(make)
      if (direct.ok) throw new Error(`expected ${name} to be refused`)
      expect(direct.error.message).toContain("could not be read")
      const onError = await errorCarrying(() => new Map([["fn", make()]]))
      if (!onError.ok) throw new Error(`${name}: host Error was lost: ${onError.error.message}`)
      expect(onError.value).toEqual(["Error", "host failed", "E_HOST", false, false])
    }
  })

  test("a Uint8Array re-prototyped as a plain object keeps its Uint8Array brand", async () => {
    const bytes = new Uint8Array([7, 8])
    Object.setPrototypeOf(bytes, Object.prototype)
    const outcome = await runWithGive(
      () => bytes,
      "const b = give(); return [b instanceof Uint8Array, b.length, [...b]]",
    )
    expect(outcome).toMatchObject({ ok: true, value: [true, 2, [7, 8]] })
  })

  test("a StreamingResponse over a Response with a throwing body getter leaves a host Error intact", async () => {
    class ThrowingBodyResponse extends Response {
      constructor() {
        super("hi")
        Object.defineProperty(this, "body", {
          configurable: true,
          get() {
            throw new Error("body boom")
          },
        })
      }
    }
    const stream = new StreamingResponse(new ThrowingBodyResponse())
    const direct = await runWithGive(() => stream)
    if (direct.ok) throw new Error("expected throwing response body to fail")
    expect(direct.error.message).toContain("could not be read")
    const onError = await errorCarrying(() => stream)
    if (!onError.ok) throw new Error("host Error was lost: " + onError.error.message)
    expect(onError.value).toEqual(["Error", "host failed", "E_HOST", false, false])
  })
})
