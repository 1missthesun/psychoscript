import { reuseRule, setRoundTrip } from "../src/runtime/execute.js"
import { accessorRule, nativeRule } from "../src/runtime/objects.js"

// Every test run checks that natives are made only with the intrinsics, and that no built-in reaches a program
// getter or setter it has no path for.
nativeRule.check = true
accessorRule.check = true

// Every runtime shares one list of idle runtimes, so a test runs on built-ins earlier tests left clean: a run that
// could see anything of an earlier one fails the suite somewhere.
reuseRule.shared = []

if (process.env.PSYCHOSCRIPT_ROUNDTRIP === "1") {
  setRoundTrip(true)
}
