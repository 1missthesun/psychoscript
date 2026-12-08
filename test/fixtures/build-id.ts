// Prints this process's snapshot build id, from a runtime made with as few of the package's modules as it takes, so
// the id can be compared across entry points (`bun --preload <module> build-id.ts`). `version` sets another package
// version first, and `opcode` adds an opcode.
import packageJson from "../../package.json" with { type: "json" }
import { Op } from "../../src/opcodes.js"
import { Interpreter } from "../../src/runtime/interpreter.js"
import { createBuiltins } from "../../src/runtime/intrinsics.js"
import { buildId } from "../../src/snapshot.js"

if (process.argv[2] === "version") packageJson.version = "99.0.0"
if (process.argv[2] === "opcode") Object.assign(Op, { EXTRA: 1000 })
new Interpreter({ builtins: createBuiltins() })
console.log(buildId())
