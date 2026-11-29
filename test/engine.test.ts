import { describe, expect, test } from "bun:test"
import path from "node:path"
import { currentEngine, stackEngine } from "../src/engine.js"
import { Runtime } from "../src/index.js"

const root = path.join(import.meta.dir, "..")

const output = async (command: Array<string>) => {
  const child = Bun.spawn(command, { cwd: root, stdout: "pipe", stderr: "pipe" })
  const [stdout, stderr] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text()])
  expect({ code: await child.exited, stderr: stderr.replace(/^.*ExperimentalWarning.*\n?/gm, "") }).toMatchObject({ code: 0 })
  return stdout.trim()
}

// The option is process-wide (the first one given wins), so it is tested in a process of its own.
describe("engine", () => {
  test("the first runtime made with `engine` decides, over what the host suggests", async () => {
    expect(await output(["bun", path.join(import.meta.dir, "fixtures/engine-option.ts"), "v8"])).toBe("v8")
  })

  test("Bun is JavaScriptCore", () => {
    expect(currentEngine()).toBe("jsc")
  })

  test("Error.stack's layout on JavaScriptCore says jsc", () => {
    expect(stackEngine()).toBe("jsc")
  })

  test.skipIf(Bun.which("node") === null)("Node is V8", async () => {
    const script = 'import("./src/engine.ts").then((m) => console.log(m.currentEngine(), m.stackEngine()))'
    expect(await output(["node", "--input-type=module", "-e", script])).toBe("v8 v8")
  })

  test("an unknown engine is refused", () => {
    expect(() => Runtime.make({ engine: "rhino" as "jsc" })).toThrow(RangeError)
  })
})
