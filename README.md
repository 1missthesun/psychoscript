# psychoscript

A confined, resumable JavaScript interpreter. Programs are compiled to bytecode and run on a VM with no ambient
access: no file system, network, process or timers. The only way a program reaches the outside world is through the
host functions you give it. A run can be suspended while it waits, saved to bytes, and resumed later, in the same
process or another one, with the same result.

Use it to run code you don't fully trust (from a model, a user, a plugin) against an API you control, and to keep
long-running programs alive across restarts.

## Install

```sh
npm install psychoscript
bun add psychoscript
```

Requires Node ≥ 24 or Bun ≥ 1.4, or a browser: Chrome and Edge ≥ 140, Firefox ≥ 134, Safari ≥ 18.2 (for
`Promise.withResolvers`, `Uint8Array` base64 and hex, and `RegExp.escape`; a program calling `Math.sumPrecise` needs
Chrome 147, Firefox 137 or Safari 26.2). In a browser the page must be a secure context (HTTPS or `localhost`), since
each run gets its id from `crypto.randomUUID`, and programs get no `Buffer`. The API is Promise-based and has no
dependency on Effect; `psychoscript/effect` offers the same API over [Effect](https://effect.website) (see
[Using Effect](#using-effect)).

## Quick start

```ts
import { Host, Runtime } from "psychoscript"

const runtime = Runtime.make({
  globals: () => ({
    double: Host.fn(([n]) => Number(n) * 2),
  }),
})

const result = await runtime.execute("return [await double(21), [1, 2, 3].map((x) => x + 1)]")
console.log(JSON.stringify(result))
// {"ok":true,"value":[42,[2,3,4]],"metadata":null}
```

A result is `{ ok: true, value }` or `{ ok: false, error: { kind, message, location?, suggestions? } }`, plus `logs`
from `console`, `warnings`, and the run's `metadata`. The value crosses as `JSON.stringify` would serialize it (details
in [`interpreter-support.md`](interpreter-support.md)). A failure's `message` reads as Node prints an uncaught error:
`name: message` and the program's stack, such as `Error: No file c.txt\n    at <program>:1:1`; `location` is the
line and column of its innermost frame. A syntax error's `message` also shows the source there, with a `^` under the
column.

`execute(code, { signal })` and `program.run({ signal })` stop when the signal aborts: every host call's `call.signal`
aborts, and the run rejects with a `DOMException` named `"AbortError"` (its `cause` is the signal's reason). A host
call that ignores its signal is not waited for.

```ts
import { Host, Runtime } from "psychoscript"

const runtime = Runtime.make({
  globals: () => ({
    slow: Host.fn(
      (_, call) =>
        new Promise((resolve) => {
          const timer = setTimeout(resolve, 60_000)
          call.signal.addEventListener("abort", () => {
            clearTimeout(timer)
            console.log("host call aborted")
          })
        }),
      { type: "async" },
    ),
  }),
})

const controller = new AbortController()
setTimeout(() => controller.abort("user cancelled"), 10)
try {
  await runtime.execute("return await slow()", { signal: controller.signal })
} catch (error) {
  console.log(error.name, error.cause)
}
```

```
host call aborted
AbortError user cancelled
```

## Suspend and resume

`runtime.program(code)` gives a run you control: `run()` runs it, and `suspend()` stops it and returns its state.
`toBytes` and `fromBytes` turn that state into bytes and back; `runtime.resume` continues it.

```ts
import { Host, Runtime, fromBytes, toBytes } from "psychoscript"

const code = `
  let total = 0
  for (const n of [1, 2, 3]) total += await fetchNumber(n)
  return total
`

// First process: the host call never finishes, so the run waits; suspend it there.
const waiting = Runtime.make({
  globals: () => ({
    fetchNumber: Host.fn(([n]) => (n === 2 ? new Promise(() => {}) : n * 10), { type: "async", idempotent: true }),
  }),
})
const program = waiting.program(code)
const running = program.run()
await new Promise((resolve) => setTimeout(resolve, 10))
const outcome = await program.suspend()
await running
const bytes = toBytes(outcome.state)
console.log("saved", bytes.length, "bytes")

// Later, anywhere with the same build and globals: resume from the bytes.
const runtime = Runtime.make({
  globals: () => ({
    fetchNumber: Host.fn(([n]) => n * 10, { type: "async", idempotent: true }),
  }),
})
const result = await runtime.resume(fromBytes(bytes)).run()
console.log(JSON.stringify(result))
// saved 5402 bytes
// {"ok":true,"value":60,"metadata":null}
```

The aborted call to `fetchNumber(2)` runs again on resume with the same `call.key`, which is why it is marked
`idempotent` (a predicate could decide that from the arguments, per call). Without that, `suspend()` rejects with a
`SuspendError` while the call is in progress, and the run goes on. A snapshot records the build that wrote it (a hash of
the format, opcodes, prelude, codecs and built-ins, not the package version); resuming it in another build, or from
malformed bytes, rejects with a `SnapshotError`.
`suspend({ maxBytes })` caps the snapshot size.

### Experimental: persistent sessions

`runtime.experimental.session(options?)` keeps one interpreter alive across sequential or cooperatively concurrent
`eval(code, options?)` / `program(code, options?)` calls so top-level `let`, `const`, `var`, `function`, and `class`
declarations persist (and can be redeclared across calls with any kind; redeclaring `let`, `const`, or `class` allocates a fresh binding cell so running cells and earlier closures keep theirs, while `var`/`function` pairs share the live cell; top-level declarations cannot shadow host globals). Active
cells interleave at `await` with isolated per-cell `logs`, `bindings`, `runId`, cancellation, and timeouts.
`session.save(options?)` snapshots the idle session in the same build-pinned format (pruning cell sources that no live
function references), and `runtime.experimental.restore(state, options?)` loads it back (allowing host globals to be
added or unused ones removed while still rejecting missing referenced/mutated host globals). `session.suspend(options?)`
(or `program.suspend(options?)`) snapshots all active cells together into one snapshot; `runtime.experimental.resume(state, options?)`
returns `{ session, program, programs }` and still requires identical host globals. Passing a pluggable `store: { put, get }` (sync or
async) enables `session.unload(names?)` to move cold top-level bindings (grouping shared objects into islands) out of
memory and fault them back in lazily on access. `session.trim({ idleCells?, minBytes?, all? })` picks them itself: every
group no cell used in the latest `idleCells` cells (default 1) and estimated at `minBytes` encoded bytes or more
(default 16 KiB), or every group with `all: true`. It returns the groups it unloaded with their bytes, the idle groups
it kept because a binding in use shares them, and how many groups were loaded back since the last `trim()`. A call
with nothing newly idle costs about as much as listing the binding names. `session.bindings()` returns a summary (`lastCell`, `lastUsedCell`,
`loaded`, `storeKey`, and a `sizeHint` counted a bounded way into nested values) without running getters or reading
`store`; `lastUsedCell` is the latest cell that read or wrote a binding as it ran, through earlier cells' closures too.
A session snapshot's `header.session.storeKeys` lists every store key it references, and a suspended one's
`header.session.runIds` the run ids of its cells.
Available on both `psychoscript` and `psychoscript/effect`; may change without compatibility guarantees.

## Host functions

`globals` is called for each run (and again on resume) with the `Run`: its `id`, and `metadata`, JSON the host keeps
with the run. It returns the program's globals; they shadow built-ins of the same name, and plain objects of host
functions act as namespaces (`fs.read(...)`). Arguments reach the host as copies, and results are copied back. A tagged
template's host tag receives both the cooked strings and their original `raw` strings, followed by the substitutions.

- **`Host.fn(f, options)`**: `f(args, call)` returns a value or a Promise, or throws. `call` has the call's `key`, a
  `signal`, and `suspending()`. `options.type`:
  - `"sync"` (default): the program waits for the result.
  - `"async"`: the program gets a promise at once. Add `idempotent: true` if it is safe to run twice, so the run can
    be suspended while the call is in progress; `idempotent: (args) => ...` decides per call, from the arguments as
    they crossed to the host, once when the call is queued. A throwing predicate, or one that doesn't return `true`,
    leaves the call not idempotent.
  - `"sync-thenable"`: like `sync`, but an object result can also be awaited.

  `constructible: true` allows `new`; `takesFunctions: true` lets it receive functions it returned earlier;
  `source` gives the function the program sees the `name` and `length` of; `snapshot: { encode, decode }` keeps
  functions inside its results across a resume; `properties` attaches own members
  (methods, nested objects, constants) so one global or returned function can be both callable and have properties
  (plain functions' own enumerable properties cross the same way).
- **`Host.getter(f, options)`**: a lazy, getter-only property on a host object (or `properties`). `f(call)` runs only
  when the program reads the property, and may return a plain value, a Promise, or (in the Effect API) an Effect —
  suspending the read until it settles and converting the result through the host boundary. `options.enumerable`
  defaults to `true`; `options.snapshot` keeps functions inside its results across a resume.
- **`Host.observe(value, { before, after })`** (Promise and Effect APIs): wraps a `Host.fn`, a
  `Host.durableFn`, a `Host.getter`, a `Host.namespace` or a plain JS function with hooks around every call: `before` runs before the
  work (returning a Promise or Effect in the respective API), and `after` runs once when the call really ends, with
  `success`, `failure` or `interrupted` (a suspend fires it not at all). For a durable function `before` runs once,
  before `start` and never on a resume, and `after` runs when `wait` ends, or when `cancel` ends a real abort that
  `wait` did not report; a `start` stopped by a suspend reports nothing, and a phase stopped before its `before`
  finished reports nothing either. Within a run, `before` and `after` get the
  same call object; a run resumed in a fresh runtime has no `start`, so its `after` gets a new object with the same
  `key` and `args`. A namespace observes whatever `resolve(path)` gives (a `HostFailure` still throws), and the
  function members of properties are observed too. The hook's call has the `args`, the call's `key`, and the `path`
  (`[]` for a direct call, the namespace's resolved path, or a property's key and those below it); in the Promise API
  it has no `context`, and in the Effect API it has the run's context. Every option and property key stays the
  function's own, a plain JS function is lowered as a plain host global is (sync, taking functions, keeping its name
  and length), and `Host.observe(fn, {})` is `fn`. `Host.Observed` is the type it returns, and in the Effect API the
  hooks may need services of their own, separately (`Host.ObserveHooks<R1, R2>`). A sync function with sync hooks
  stays synchronous in the Promise API.
- **`Host.durableFn({ start, wait, cancel, properties })`**: work that keeps running across a suspend. `start` returns JSON kept in
  the snapshot; `wait(data)` gets the result (again after a resume); `cancel(data)` runs if the run ends without it.
- **`Host.namespace({ keys, resolve })`**: a lazy object for large catalogs. `keys(path, runId)` lists names under a
  path and `resolve(path, runId)` returns the function for `ns.a.b(...)`, or `Host.missing(message, suggestions)`; both
  receive the calling run's (or concurrent session cell's) `runId`.
- **`Host.fail(kind, message, suggestions)`**: throw it to give the program an error with your own `kind`.
- **`StreamingResponse`**: return `new StreamingResponse(response)` to give the program a `Response`-like object whose
  body streams (`text()`, `json()`, `bytes()`, `clone()`, `body` readers, `for await`). A suspend fails with a
  `SuspendError`, leaving the run running, while the state it would save still reaches the response, its body, or a
  reader or iterator taken from it, and the body can still deliver data. A response the program dropped, or whose
  body it read to the end or cancelled, never blocks. Passing a response or its `body` back to a host function with
  `takesFunctions: true` keeps `body.getReader` callable on the host (returning `{ read, cancel, releaseLock }` with a
  non-enumerable `closed` getter), and reading it to `done: true` or cancelling it clears the suspend block the same
  way. An idle `session.save()` still saves a held response as lost: using it after a restore throws.
- **`translate`** (runtime option): what happens to a program function or promise inside an argument. By default both
  fail the call; `{ functions: "drop", promises: "await" }` drops functions (as `JSON.stringify` does) and awaits
  promises. `functions: "mark"` puts `Host.functionMarker` where each function was, in arguments and in the run's
  result, so the host sees where they were; it can't call them, and can't pass a marker back. `functions: "source"`
  puts the function's text in its place, the string `fn.toString()` gives (`function name() { [native code] }` for a
  built-in, bound or host function); the run's result still leaves functions out. `arrayBuffers: "preserve"` copies
  `ArrayBuffer`s as `ArrayBuffer`s in both directions, including `StreamingResponse.arrayBuffer()` results. By
  default (`"bytes"`) they cross as `Uint8Array`s.

```ts
import { Host, Runtime } from "psychoscript"

const files = { "a.txt": "hello", "b.txt": "world" }

const runtime = Runtime.make({
  limits: { timeoutMs: 1_000, maxOutputBytes: 64_000 },
  translate: { functions: "drop", promises: "await" },
  globals: () => ({
    now: Host.fn(() => 1_700_000_000_000),
    log: Host.fn(([value]) => JSON.stringify(value), { type: "async" }),
    fs: Host.namespace({
      keys: (path) => (path.length === 0 ? ["read"] : []),
      resolve: (path) =>
        path.join(".") === "read"
          ? Host.fn(([name]) => {
              if (!(name in files)) throw Host.fail("NotFound", `No file ${name}`, Object.keys(files))
              return files[name]
            })
          : Host.missing(`fs.${path.join(".")} is not a function`, ["fs.read"]),
    }),
  }),
})

const run = (code) => runtime.execute(code).then((r) => console.log(JSON.stringify(r)))
await run("return [fs.read('a.txt'), Object.keys(fs), now()]")
await run("return await log({ f() {}, p: Promise.resolve(1) })")
await run("fs.read('c.txt')")
await run("fs.write('c.txt', 'x')")
await run("while (true) {}")
```

```
{"ok":true,"value":["hello",["read"],1700000000000],"metadata":null}
{"ok":true,"value":"{\"p\":1}","metadata":null}
{"ok":false,"error":{"kind":"NotFound","message":"Error: No file c.txt\n    at <program>:1:1","location":{"line":1,"column":1},"suggestions":["a.txt","b.txt"]},"metadata":null}
{"ok":false,"error":{"kind":"ExecutionFailure","message":"Error: fs.write is not a function\n    at <program>:1:1","location":{"line":1,"column":1},"suggestions":["fs.read"]},"metadata":null}
{"ok":false,"error":{"kind":"TimeoutExceeded","message":"Execution timed out after 1000ms."},"metadata":null}
```

## Using Effect

```sh
npm install psychoscript effect
```

`psychoscript/effect` exports the same names with an Effect API: `execute`, `program(...).run()`, `suspend()` and
`resume(...).run()` are Effects, host functions may also return Effects (whose requirements become the runtime's
services), and `Host.durableFn` takes Effect `start`, `wait` and `cancel`. Interrupting a run interrupts its host
calls.

```ts
import { Context, Effect, Fiber } from "effect"
import { Host, Runtime } from "psychoscript/effect"

class Users extends Context.Service<Users, { readonly name: (id: number) => string | undefined }>()("Users") {}

const runtime = Runtime.make({
  globals: () => ({
    // Needs Users, so runtime.execute(...) needs it too.
    user: Host.fn(([id]) =>
      Effect.flatMap(Users, (users) => {
        const name = users.name(Number(id))
        return name === undefined ? Effect.fail(Host.fail("NotFound", `No user ${id}`)) : Effect.succeed(name)
      }),
    ),
    hang: Host.fn(() => Effect.never.pipe(Effect.onInterrupt(() => Effect.sync(() => console.log("host call interrupted"))))),
  }),
})

const users = { name: (id: number) => ["ada", "grace"][id] }
const run = (code: string) => Effect.provideService(runtime.execute(code), Users, users)

console.log(JSON.stringify(await Effect.runPromise(run("return [user(0), user(1)]"))))
console.log(JSON.stringify(await Effect.runPromise(run("return user(7)"))))
await Effect.runPromise(
  Effect.gen(function* () {
    const fiber = yield* Effect.forkChild(run("hang()"))
    yield* Effect.sleep(10)
    yield* Fiber.interrupt(fiber)
  }),
)
```

```
{"ok":true,"value":["ada","grace"],"metadata":null}
{"ok":false,"error":{"kind":"NotFound","message":"Error: No user 7\n    at <program>:1:8","location":{"line":1,"column":8}},"metadata":null}
host call interrupted
```

A host function's `Host.fail` reaches the program as a catchable error with your `kind`; other typed failures and
defects become an `ExecutionFailure`.

## Limits

`Runtime.make({ limits })` takes:

| Option           | Default | Meaning                                                                                      |
| ---------------- | ------- | -------------------------------------------------------------------------------------------- |
| `timeoutMs`      | none    | Active time a run may take, summed across resumes; checked between VM steps.                 |
| `maxOutputBytes` | none    | UTF-8 bytes kept from the result and logs (warnings get an equal budget); the rest is cut.    |
| `maxValueDepth`  | 256     | How deep a value may nest where it crosses to or from the host, and in `JSON.stringify`; 1 to 256. |

A value nested deeper than `maxValueDepth` fails with a `TypeError` in a host call's arguments or what it returns, and
a `RangeError` in the result and `JSON.stringify`. The walk a result takes when it holds a promise or a `toJSON` (and
`JSON.stringify` with a replacer) allows at least 100. A saved run keeps its depth when resumed, and the host's data at
any depth: the run's metadata, a durable call's data, and a call's result the program has yet to take, which meets the
limit when it does.

Fixed caps: a string at most 2^24 characters, a BigInt at most 2^20 − 64 bits, an array at most 10,000,000 elements,
and at most 10,000 pending promises. Exceeding one throws a `RangeError` in the
program. There is no separate memory or step-count limit: bound runs with `timeoutMs`.

### Engine

`Runtime.make({ engine })` names the JavaScript engine running psychoscript: `"jsc"` (Bun, Safari), `"v8"` (Node,
Chrome) or `"spidermonkey"` (Firefox). It is only a speed hint: it picks the program `Runtime.warmup()` runs. The first
runtime made with `engine` decides; without one, the engine comes from the host: Bun is JavaScriptCore, Node and Deno
are V8, and elsewhere (a browser) it is guessed from the layout of `Error.stack`. An unrecognized engine gets the wider
warm-up.

`await Runtime.warmup()` (`Runtime.warmup`, an `Effect`, in `psychoscript/effect`) warms the VM's main loop up
with a short program on a scratch runtime of its own, once per process: a wider one on JavaScriptCore and SpiderMonkey,
so a process that runs many different programs stays fast, a smaller one on V8, which doesn't need it. A long-lived host
should call it at startup, before its first run: on Bun, a process that skips it and then runs many kinds of programs
runs later ones up to about 4x slower. It takes about 35 ms, never touches a runtime or session, and never fails.
Nothing runs it implicitly.

### Reusing built-ins

Making a run's built-ins (`Object.prototype`, `Array`, `JSON` and the rest) is most of a short run's cost. A run hands
them to the next run, of its runtime or any other in the process, when it left every one of them as made, and only then:
a run that changed a built-in, timed out, was aborted or suspended, was resumed, or returned or failed with host work
still running keeps its own, and the next run gets new ones. A run that failed hands them on like one that returned.
Everything else (globals, bindings, host globals, logs, console state, imported modules, promises, host calls) is made
again for every run, so a run sees nothing of an earlier one, and each run gets its own runtime's limits, host globals
and options. The process keeps at most 8 idle sets, about 0.5 MB each. `Runtime.make({ reuse: false })` makes new
built-ins for every run.

Runs of the same source text, and runs restored from it, share its parse and bytecode, as runs of one
`runtime.compile` result do. One cache holds them for the whole process: the last 64 texts of up to 100,000 characters
that compiled. A text that failed to compile is compiled again next time. `runtime.compile(code)` gives a
`Script` as its `value`, with its syntax tree as `script.ast`, so a host that checks a program's tree before running it
parses it only once. Every run of the script and the cache share that tree: read it and don't change it.
`script.globals` lists, sorted, the global names the program reads or assigns: names it uses without declaring them,
such as host globals, bindings and built-ins (`console`, `undefined`). A name only read by `typeof` is left out. A host
can check it before keeping a program to run later, for a name no run will have. It is worked out the first time it is
read.

### Global object

There is no global object by default: `globalThis` is an unknown name, and a name nothing declares fails with
`Unknown identifier`. `Runtime.make({ globalObject: { name: "globalThis" } })` binds an ordinary object to that name,
as Node's `vm.createContext` does with its context object. A name no scope declares and no host global, built-in or
session binding has is looked up among its own data properties, so host globals and declarations always win:

```ts
const runtime = Runtime.make({ globalObject: { name: "globalThis", properties: { region: "eu" } } })
await runtime.execute("globalThis.count = 1; count += 1; [region, count, typeof missing]") // ["eu", 2, "undefined"]
```

Assigning a name the object doesn't have fails with `Unknown identifier`; `undeclaredAssignment: "create"` adds it
instead. `properties` is JSON. Bare names don't reach its accessor properties (`globalThis.x` does). Each run makes a
new one and saves it with its state. A session makes it once, as a `const` binding no cell may declare again, saved,
unloaded and restored like any binding; restoring a session that already has a binding of that name takes it as the
global object when it holds a plain object (as `const globalThis = {}` does) and fails otherwise. While it is unloaded,
the session keeps the names of its own properties, so looking up a name it doesn't have (`typeof missing`) never loads
it. A snapshot's `header.globalObject` records the name and `undeclaredAssignment`: a runtime without the option that
restores or resumes it uses that global object, and one whose option has another name or `undeclaredAssignment` is
refused with a `SnapshotError`. A run suspended without one (by a runtime without the option) gets a new one when it
resumes. The name can't be a built-in or host global. Only the TypeScript engine has it so far.

## Security model

- **No ambient I/O.** No `fetch`, `fs`, `process`, timers or host-engine globals; everything outside the program is a
  host function you passed.
- **No dynamic code.** No `eval`, `Function` constructor or `with`; programs are strict mode only.
- **No prototype mutation.** No `Object.setPrototypeOf`, `__proto__` assignment, legacy accessors, `Proxy` or
  `Reflect`, so a program can't change how built-ins behave.
- **Bounded.** Time via `timeoutMs`, output via `maxOutputBytes`, and the caps above. A single regular-expression
  match runs on the host engine and can't be interrupted, so a pathological pattern can run long.
- **Checked snapshots.** A snapshot is validated on resume against the build that wrote it. Store snapshots as you
  would code: whoever can edit one controls the resumed run.

## Language

Modern strict-mode JavaScript: `let`/`const`, destructuring, spread, arrow, async and generator functions (including
async generators and `for await`), classes (fields, static members, getters and setters, `extends`, `super`), object
literal getters and setters, labels, `try`/`finally`, top-level `await` and `return`, and `import`/`require` of host
globals by module name. Built-ins: `Object`, `Array`, `String`, `Number`, `BigInt`, `Math`, `JSON`, `Date`, `RegExp`, `Map`,
`Set`, `Promise`, `Iterator` helpers, errors, `DOMException`, `URL`, `URLSearchParams`, `Headers`, `AbortController`, `AbortSignal`, `TextEncoder`/`TextDecoder`,
`atob`/`btoa`, `structuredClone`, `crypto.randomUUID`/`getRandomValues`, `ArrayBuffer`, `DataView`, typed arrays, Node's `Buffer`, and
`console`.

[`interpreter-support.md`](interpreter-support.md) is the detailed support matrix.

## Not supported

Psychoscript is a language interpreter, not a full JavaScript runtime like Node, Bun, or a browser. Beyond a small set
of pure-data web/Node helpers (`URL`, `Headers`, `TextEncoder`/`TextDecoder`, `Uint8Array`, `Buffer`, `console`) and a
Promise microtask scheduler, there is no built-in runtime environment.

### Runtime and execution semantics

- **No timers or persistent event loop.** There is no `setTimeout`, `setInterval`, `setImmediate`, or
  `queueMicrotask`, and no background event loop that keeps a program alive (in the TypeScript engine,
  `AbortSignal.timeout(ms)` timers are cancelled when the run ends and stay bounded by `limits.timeoutMs` and
  `run({ signal })`). A program runs its top-level body to completion and exits; any un-awaited promises or in-flight
  host calls still pending when it returns are interrupted.
- **No ambient runtime or I/O APIs.** There is no `fetch`, `fs`, `process`, `EventTarget`,
  `Request`/`Response`/`Blob`, `WebSocket`, `Worker`, `crypto.subtle`, `Intl`, or DOM. Anything outside the program
  must be passed in as a host global.
- **No module loader or `export`.** `import` and `require` only bind host globals (and configured module aliases) before
  execution starts. Programs can't load files or packages from disk, and `export` is a syntax error.
- **No calling program functions from the host.** Host call arguments are copied across the boundary, so a host
  function can't call a program's callback (and host objects aren't classes). With `translate: { functions: "source" }`
  the host gets a program function's text instead, which it can keep and run later.

### Language and standard library

Unsupported syntax fails before the program runs, with a hint.

- **Dynamic code and sloppy mode:** `eval`, `new Function(...)`, `with`, and non-strict mode.
- **Prototype mutation and metaprogramming:** `Object.setPrototypeOf`, `__proto__` assignment, legacy
  `__defineGetter__`/`__defineSetter__`, `Proxy`, and `Reflect`.
- **Class and constructor features:** private members (`#x`), static blocks, and `new` on plain functions (only classes
  and host functions marked `constructible` can be constructed).
- **Symbols:** `Symbol()` (only `Symbol.iterator`, `Symbol.asyncIterator`, `Symbol.toPrimitive`, and
  `Symbol.toStringTag` exist).
- **Binary and weak-reference built-ins:** resizable or shared
  buffers, `WeakRef`, and `FinalizationRegistry`.
- **Non-erasable TypeScript syntax:** pass `{ typescript: true }` to `Runtime.make`, `execute`, `program`,
  `compile`, `parseProgram`, `experimental.session`, or `session.eval` to run erasable TypeScript (type annotations,
  `interface`, `type`, `as`, `satisfies`, `!`, generics, `import type`/`export type`, `declare`, type-only
  `namespace`, overload signatures, and class member modifiers are erased at compile time). Syntax with runtime meaning
  (`enum`, `namespace` with values, parameter properties, decorators, `import x = require`, `export =`, and
  `<T>expr` assertions) is refused with `UnsupportedSyntax` at its line.

## Determinism

Runs are deterministic except for built-ins that read the host engine: `Math.random()`, `Date.now()` and `new Date()`
with no arguments, and `crypto.randomUUID()`/`crypto.getRandomValues()`. There is no option to seed them. A host
that needs reproducible runs can shadow them, since globals replace built-ins of the same name (for example a `Math`
global whose `random` is a seeded `Host.fn`); the replacement is the whole object, so it must provide every member
the program uses.

## test262

The interpreter is tested against [test262](https://github.com/tc39/test262) at a pinned revision (`250f204f`, in
`test/test262/manifest.json`). The files aren't committed and CI doesn't run them yet: sync a local checkout (see
[`test/test262/README.md`](test/test262/README.md)) and run `bun test test/test262.test.ts`. The sync leaves out
features that are out of scope by design (prototype mutation, `Proxy`, `eval`, sloppy mode and others). Of the
22,469 files it keeps, 19,802 pass and 2,667 are skipped as known gaps (`test/test262/skipped.txt`), with no failures.

## Development

```sh
bun install
bun run check            # typecheck, tests, and a packed-tarball check; run before pushing
bun run test:roundtrip   # tests that also save and restore state mid-run
bun run bench
bun run build            # dist/
bun run script/sync-test262.ts ~/development/test262 && bun test test/test262.test.ts
```

A Rust implementation of the language lives in [`rust/`](rust/README.md).

## License

MIT. Files under `test/test262` come from test262 under its own license (`test/test262/LICENSE.test262`), and
`test/LICENSE.wpt` covers adapted web-platform-tests.
