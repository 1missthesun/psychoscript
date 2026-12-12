import { describe, expect, test } from "bun:test"
import { Runtime, toBytes } from "../src/index.js"

// Differential fuzz for restartable faults (see `Vm.fault`): random cells run on a session that never unloads and on
// a twin that unloads everything before every cell (so each op that reads or writes a binding faults, with live
// operands on the stack) and is saved and restored every few cells. Both must give the same results.

const random = (seed: number) => () => {
  seed = (seed * 1103515245 + 12345) & 0x7fffffff
  return seed / 0x80000000
}

const program = (seed: number, global: boolean) => {
  const rand = random(seed)
  const pick = <T,>(items: ReadonlyArray<T>): T => items[Math.floor(rand() * items.length)]!
  const v = () => `v${Math.floor(rand() * 6)}`
  const g = () => `g${Math.floor(rand() * 3)}`
  const f = () => `f${Math.floor(rand() * 3)}`
  const expr = (depth: number): string => {
    const leaves = [() => String(Math.floor(rand() * 9)), v, () => `typeof ${v()}`, ...(global ? [g, () => `typeof ${g()}`] : [])]
    if (depth === 0 || rand() < 0.3) return pick(leaves)()
    const e = () => expr(depth - 1)
    return pick([
      () => `(${e()} + ${e()})`,
      () => `10 - (${e()})`,
      () => `[${e()}, ${e()}, ${e()}]`,
      () => `({ a: ${e()}, b: [${e()}] })`,
      () => `pair(${e()}, ${e()})`,
      () => `\`\${${e()}}-\${${e()}}\``,
      () => `(${e()} ?? ${e()})`,
      () => `${f()}()`,
    ])()
  }
  const cell = () =>
    pick([
      () => `${pick(["let", "var", "const"])} ${v()} = ${expr(2)}`,
      () => `const ${f()} = () => ${expr(2)}`,
      () => `${v()} = ${expr(2)}`,
      () => `${v()} += ${expr(1)}`,
      () => expr(3),
      () => expr(3),
      ...(global
        ? [() => `globalThis.${g()} = ${expr(2)}`, () => `${g()} = ${expr(2)}`, () => `delete globalThis.${g()}`]
        : []),
    ])()
  return ["const pair = (a, b) => [a, b]", ...Array.from({ length: 30 }, cell)]
}

const store = (async: boolean): Runtime.SessionStore => {
  const blobs = new Map<string, Uint8Array>()
  return {
    put: (bytes) => {
      const key = `blob_${blobs.size + 1}`
      blobs.set(key, new Uint8Array(bytes))
      return key
    },
    get: (key) => (async ? Promise.resolve(blobs.get(key)!) : blobs.get(key)!),
  }
}

const outcome = async (result: Promise<Runtime.Result>) => {
  const settled = await result.catch((error: unknown) => ({ ok: "threw" as const, error: String(error) }))
  return settled.ok === true ? { value: settled.value } : { error: "error" in settled ? settled.error : settled }
}

describe("unloading is invisible to programs", () => {
  for (const global of [false, true]) {
    for (const async of [false, true]) {
      test(`globalObject ${global ? "on" : "off"}, ${async ? "async" : "sync"} store`, async () => {
        const runtime = Runtime.make(global ? { globalObject: { name: "globalThis" } } : {})
        for (let seed = 1; seed <= 12; seed++) {
          const cells = program(seed, global)
          const blobs = store(async)
          const twin = runtime.experimental.session()
          let paged = runtime.experimental.session({ store: blobs })
          for (const [i, code] of cells.entries()) {
            if (i % 2 === 0) await paged.trim({ all: true })
            else await paged.unload()
            if (i % 5 === 4) paged = runtime.experimental.restore(toBytes(paged.save()), { store: blobs })
            const expected = await outcome(twin.eval(code))
            expect({ seed, code, got: await outcome(paged.eval(code)) }).toEqual({ seed, code, got: expected })
          }
          const names = "[" + ["v0", "v1", "v2", "v3", "v4", "v5", "f0", "f1", "f2"].map((name) => `typeof ${name}`).join(", ") + "]"
          expect(await outcome(paged.eval(names))).toEqual(await outcome(twin.eval(names)))
        }
      })
    }
  }
})
