// Prints the engine the warm-up would use after a runtime is made with `engine` from argv, in a fresh process.
import { Runtime } from "../../src/index.js"
import { currentEngine } from "../../src/engine.js"

Runtime.make({ engine: process.argv[2] as "v8" })
Runtime.make({ engine: "spidermonkey" })
console.log(currentEngine())
