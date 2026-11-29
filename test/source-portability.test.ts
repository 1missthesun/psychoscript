import { expect, test } from "bun:test"
import path from "node:path"
import { parse } from "acorn"

// psychoscript runs in browsers as well as Node and Bun, so src/ imports no Node modules and uses a Node-only global
// only in a file that checks it with `typeof`.

const root = path.join(import.meta.dir, "..", "src")
const nodeOnly = new Set(["process", "Bun", "Deno", "require", "__dirname", "__filename", "setImmediate", "Buffer"])
// Its global is installed only where the host has a Buffer (runtime/globals.ts).
const allowed = new Set(["stdlib/buffer.ts: Buffer"])
const transpiler = new Bun.Transpiler({ loader: "ts" })

test("src imports only its own files, acorn and effect, and touches Node-only globals only behind typeof", async () => {
  const found = await Promise.all(
    Array.from(new Bun.Glob("**/*.ts").scanSync(root)).map(async (file) => {
      const code = await Bun.file(path.join(root, file)).text()
      const imports = transpiler
        .scanImports(code)
        .map((entry) => entry.path)
        .filter((specifier) => !specifier.startsWith(".") && specifier !== "acorn" && specifier !== "effect")
      const names = globals(parse(transpiler.transformSync(code), { ecmaVersion: "latest", sourceType: "module" }))
      const guarded = new Set(names.filter((name) => name.guarded).map((name) => name.name))
      return [...imports, ...names.filter((name) => !guarded.has(name.name)).map((name) => name.name)]
        .map((name) => `${file}: ${name}`)
        .filter((entry) => !allowed.has(entry))
    }),
  )
  expect([...new Set(found.flat())]).toEqual([])
})

// Identifiers naming a Node-only global, skipping property names and keys; `guarded` marks `typeof name`.
const globals = (node: unknown, guarded = false): Array<{ name: string; guarded: boolean }> => {
  if (Array.isArray(node)) return node.flatMap((item) => globals(item))
  if (typeof node !== "object" || node === null) return []
  const record = node as Record<string, unknown>
  if (record.type === "Identifier") return nodeOnly.has(record.name as string) ? [{ name: record.name as string, guarded }] : []
  if (record.type === "UnaryExpression" && record.operator === "typeof") return globals(record.argument, true)
  return Object.entries(record)
    .filter(([key]) => record.computed || !((record.type === "MemberExpression" && key === "property") || key === "key"))
    .flatMap(([, value]) => globals(value))
}
