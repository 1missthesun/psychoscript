# Changelog

## Unreleased

- Mobile live runs: `sliceBudgetMs` counts the run thread's CPU time on Windows too. It counted wall-clock time there,
  so on a busy machine a run that was waiting, or hadn't been scheduled, could be stopped as computing too long. The
  live runner now uses `psychoscript::thread_clock` instead of a clock of its own.
- Blood: invoked own accessor getters via `ops_prop_read` in `structuredClone` (`bi_web_clone_value`) for `KIND_ORDINARY`
  and `KIND_ERROR` instead of cloning the raw `PROP_ACCESSOR` table index stored in `p.val` as a NaN-boxed `f64`,
  re-checked `PROP_ENUM` on `KIND_ORDINARY` keys, rooted `seen` source/clone pairs, snapshotted string keys, and
  in-flight `Map` keys/values in `vm.temp_roots` (truncated in `bi_web_structured_clone`), and guarded `KIND_ARRAY` and
  `KIND_MAP`/`KIND_SET` loops against getters shrinking or clearing the source container.

- Blood: charged `vm.meter` on unbounded heaps for string, typed-array, array, and `JSON.parse` allocations (including
  the ASCII fast path), raised `GC_UNBOUNDED_SLACK` from 512 KiB to 8 MiB (and clarified `GC_UNBOUNDED_GROWTH` counts
  slots, not bytes), triggered `vm_gc_if_needed` at the outermost `vm_exec_loop` instruction boundary (`stop == 0` and
  `native_depth == 0`) after `OP_CALL` / cold opcodes when `meter.spent >= GC_UNBOUNDED_SLACK` (tracking `native_depth`
  in `vm_construct` and `ops_value_to_json`, gating unbounded `FUEL_CHECK_INTERVAL` GC on the same outermost boundary
  so nested callbacks defer collection until return, and rooting `new Promise`/`prom_run_thenable` resolvers,
  generator/async-generator `aux_id` across frames/jobs/`running_job`/promise reactions/`iter_async_gen_pump`,
  re-entrant `prom_drain_jobs` outer `running_job` (including `aux_id`), and
  `String.raw`'s `raw`), split
  `HeapMeter.meas_spent` from `HeapMeter.spent` so non-collecting `vm_check_heap_limit` measurements no longer starve
  `gc_collect` on bounded heaps, and recorded the post-collection baseline in `rt_gc_vm` (`abi_gc_collect`).

- Blood: added mark-sweep reclamation and a lowest-index-first free list (`free_bigints` + `big_alive`) for
  `heap.bigints`, truncating trailing dead slots and releasing dead limb vectors; paced `vm_gc_if_needed` on live
  `BigInt` growth (both bounded and unbounded heaps, with `GC_UNBOUNDED_BIGINT_GROWTH = 16384`) and charged
  `vm_alloc_bigint` against `vm.meter`; updated `HEAP_BIGINT_BYTES` to 32 bytes (counting every live reachable
  `BigInt`, including `0n`, and skipping dead ones in `gc_measure_bytes`); emitted sparse live-only `user_bigints`
  entries (optional `"id"`) in `PSB1` snapshots when the arena has reclaimed holes and fits under 65,536 (rejecting
  references to dead slots and rebuilding `free_bigints` on restore); and rooted transient `BigInt`s across
  `ToPrimitive` pairs, `==`, `ops_add` string-concat GC, fused element-store slow paths, `ops_get_elem`/`ops_set_elem`,
  `ops_set_prop` (`global_obj` sync), `OP_SET_SUPER`, `vm_push_closure_frame` (under `max_objects`),
  `OP_ITER_STEP_PAIR`/`OP_ITER_REST`, `iter_get_ctx`/`iter_get_async_ctx`/`ops_array_spread`,
  `Iterator.prototype.{filter,find,reduce}`, saved exceptions across iterator close, `TypedArray` collection/ctor/`from`/`of`/`set`/`toSorted`
  and `BigInt64Array`/`BigUint64Array` `sort`/`filter`/`find`/`findLast` (plus `map`'s destination),
  `Array.prototype.{sort,toSorted,filter,find,reduce}` and sparse `shift`/`unshift`/`splice`/`reverse`,
  `Object.entries` (under `max_objects`), `Object.fromEntries`, `Object.defineProperty` (including existing accessor `get`/`set`),
  `URLSearchParams`/`Headers` iterable constructors, `Function.prototype.apply`/`Reflect.{apply,construct}`,
  `AggregateError`, `new Map(iterable)`, `Set.prototype` composition methods, `JSON.stringify` `toJSON` lookup,
  and re-entrant `prom_drain_jobs` (preserving the outer `running_job`).

- Blood: bounded the cached decimal-suffix check in `str_concat_str_i64` (`cl - an <= 4`, `is_ascii`, and `acc <= nu`
  for `nu < 8192`) so a GC-recycled grow-buffer string ID holding 20+ trailing ASCII digits cannot overflow `u64` and
  trap; also avoided `div * 10` overflow in `str_push_dec_small`.

- Blood: encoded and restored user-added/mutated own properties on `vm.global_obj` (`globalThis`) in `PSB1` v1/v2
  snapshots via an optional `global_props` field (omitted when `global_obj` has no own properties, so existing
  snapshots stay byte-for-byte compatible), rebuilt its `prop_idx`, validated its properties in
  `snap_validate_restored`, preserved `vm.globals` bindings referencing `vm.global_obj`, and routed `ops_set_prop_ic`
  writes on `vm.global_obj` through `ops_set_prop` so `vm.globals` stays in sync on repeated writes.

- Blood: rooted live slots across GC-triggering callbacks and default-parameter evaluation in `Map.groupBy`,
  `Object.groupBy` (and `bi_core_list_from_iterable`), `JSON.parse` revivers (`reviver`, input text, `holder`,
  snapshot `raw_val`/`source_sid`, and `bi_json_internalize` locals), and `vm_collect_roots` (`frames[i].args_obj` and
  live coroutine `saved.args_obj`); re-charged `Map.groupBy`/`Object.groupBy` after mid-walk measurements; and removed
  the duplicate 16-byte charge in `ops_array_spread` (stopping immediately when `ops_dense_push` sets `has_fatal`).

- Blood: completed a full sweep of `heap.arrays` growth sites for `max_heap_bytes` accounting: charged and bounded
  `ops_dense_write` and `ops_dense_push`, non-spread items in `Array.prototype.concat`, `Array(...)` / `Array.of`,
  `Array.prototype.splice` (removed slice), `bi_arr_put`, `Object.defineProperty` array length (16 B/elem + pending
  re-charge), `Object.getOwnPropertySymbols`, `Object.groupBy`, `Map.groupBy`, `AggregateError`,
  `Buffer.prototype.toJSON`, `structuredClone` arrays, `JSON.parse` reviver snapshot arrays, rest/`arguments` arrays,
  and promise combinator result arrays; and fixed `lbl_branch` pin leaks in `Array.prototype.{some,every,find}`.

- Blood: counted `OBJ_BUILTIN`-pinned user objects above `heap.builtin_watermark` in `gc_measure_bytes` (only permanent
  built-ins below the watermark are zero-cost, closing the temporary-pin blind spot across `array`, `collections`,
  `core`, `typed`, and `iter`); added post-fill `vm_heap_point_slot` checks (re-charging after mid-fill measurements)
  to `Array.prototype.{slice,concat,flat,flatMap,toReversed,toSpliced,with,map,filter,toSorted}` and `Array.fromAsync`;
  added length/reserve/meter checks to `flat`, `flatMap`, `fromAsync`, and `ops_dense_set_len`; and fixed an unpin leak
  on labeled-branch failure in `Array.prototype.filter`.

- Blood: charged the heap meter (and checked `vm_budget_point` with `temp_roots`) in the plain-object `Object.assign`
  fast path; changed `bi_arr_bytes` to `HEAP_ELEMENT_BYTES` (16 bytes) and preserved pending pre-fill charges across
  `bi_arr_charge` and `Array.from` so `max_heap_bytes` cannot be skipped after an empty-array measurement; charged
  regex capture elements in `String.prototype.split` and `matchAll`; and kept labeled thenable resolution slots rooted
  across `lbl_decide`.

- Blood: moved temporary session-drain promise roots off `vm.module_roots` onto a dedicated LIFO `vm.temp_roots` (and
  traced `vm.modules_loaded` / `vm.module_ns_cache` directly) so async `import()` / `require()` caches survive GC;
  rooted `pid` and `value` across `prom_resolve` / `prom_read_then` after claiming a promise resolver (and guarded
  `!is_host` when tracing `PROM_NATIVE_RESOLVER`); and charged the heap meter in the plain-object `Object.keys` /
  `Object.values` / `Object.entries` fast paths and `for..in` iterator `extra_keys`.

- Blood: stopped running a full-heap mark pass on every session/REPL finish, throw, suspend, and snapshot restore by
  computing `rt_heap_bytes` lazily while the active VM is alive; paced `vm_heap_point_slot` through the heap meter
  without letting non-collecting `vm_check_heap_limit` calls advance the GC baseline; paced `vm_gc_if_needed` on live
  object/string counts (reusing freed slots instead of growing arenas exponentially); and ran `vm_gc_if_needed` at the
  end of short session and REPL turns.
- Blood: stopped permanently rooting every `vm.cells` slot and finished coroutine's saved frame in `vm_collect_roots`
  (now traces reachable cells through closures including `bound_this_cell`, generators, active/suspended frame locals,
  and REPL bindings, clears and recycles unmarked cells, recycles finished coroutines after returned thenables settle,
  drops settled `pending_calls`, and clears finished promise-combinator result buffers); also surfaced fatal limit
  diagnostics from `rt_session_call` and `rt_resume_call` instead of masking them as invalid JSON.

- Blood: added `rt_snapshot_to_bytes_bounded(rt, max_bytes)` (checks an O(1) lower bound including cumulative REPL
  source bytes before allocating, writes into a single buffer with the 16-byte `PSB1` header reserved up front, and
  aborts early inside encoder loops when exceeding `max_bytes`), and exposed the `DIAG_*` diagnostic kind constants and
  `diag_kind_name` as `pub`. Also preserved fatal `Diagnostic.kind` when parsing REPL per-cell bindings and enforced
  `vm_check_heap_limit` after resuming a REPL cell.

- Blood: added persistent REPL sessions (`rt_repl_start`, `rt_repl_add_host_global`, `rt_repl_eval_resumable`,
  `rt_repl_eval_resumable_batch`, `rt_repl_cancel`, `rt_repl_bindings_json`, `rt_is_repl`, `rt_repl_is_busy`) alongside
  existing `rt_session_start`/`rt_session_call`, with persistent top-level `var`/`let`/`const`/`function`/`class` cells,
  redeclaration rules, host-global and per-cell binding shadowing guards, isolated per-cell logs/limits, rollback of
  uninitialized declarations and orphan TDZ adoption, and `PSB1` v2 snapshot round-trips (idle and mid-cell suspended).

- Blood: a fatal limit (`timeout_ms`, `slice_ms`, `max_steps`, `max_heap_bytes`) hit during `rt_resume_call` (or while
  converting a session's return value to JSON) now marks the session permanently failed, matching `rt_session_call`.
  Later `rt_session_call`, `rt_resume_call`, and `rt_snapshot_to_bytes` calls now fail instead of continuing on the
  aborted session VM. Ordinary exceptions thrown after a resume still keep the session alive.

- Blood: `rt_resume_call` no longer charges the time a run spent waiting for a suspended host call to `timeout_ms` or
  `slice_ms`, so a late answer no longer stops the run with `TimeoutExceeded` / a slice failure. The program work done
  while settling the call (its promise jobs) is now charged instead of being dropped.

- Blood: a promise rejected and never awaited after a suspended host call was answered with `rt_resume_call` now
  becomes a `warnings` diagnostic, as it already did before the first suspension and does in the TypeScript engine.
  Before, the run ended `ok` with no warning.

- TypeScript engine: added `AbortController`, `AbortSignal` (`abort`, `timeout`, `any`, `aborted`, `reason`,
  `onabort`, `throwIfAborted`, `addEventListener`/`removeEventListener`), and `DOMException`. Program
  `AbortSignal`s passed to host functions cross as linked host `AbortSignal`s, `DOMException` crosses in both
  directions (preserving `name`, `message`, and `code`), and snapshots preserve abort controllers, listeners,
  composite links, timeout deadlines, and linked `AbortSignal`s inside in-flight `HostCall` arguments (bumping the
  TypeScript snapshot `FORMAT` from 5 to 6).

- Calling a template literal or another tagged template as a template tag (for example ``` `a ``b`` c` ``` or
  ``` String.raw`a ``b`` c` ```, usually caused by an unescaped backtick inside a template literal) now raises the same
  catchable `TypeError` pointing at the second template's opening backtick with a message explaining what happened and
  how to write `` \` `` for a literal backtick, in both the TypeScript and Rust engines. Dead branches and non-template
  tags are unchanged.

- Rust (std modules): every error location and `stack` line in a module or entry that imports is a line and column of
  the source as written. The lowering rewrites references to imports (`b()` to `(0,ns.b)()`, a read to `ns.b`,
  `import()` to a call on the module runtime, declarations blanked or erased), and every column after such a rewrite
  on its line was off by the difference in length: `const y = a(1) + null.x` failed at 2:29 instead of 2:18. The
  loads and export getters it adds in a prologue line were reported on that line, at columns past the end of the
  source's line (`at <program>:1:44` for a module that threw while it was imported); they are reported at the import
  or export declaration they come from. The lowering records both in a `psychoscript::PositionMap`, handed to the
  compiler with `CompileOptions::positions`; the map is kept with the compiled program or module, in module bytes and
  in a suspended run's state. `CompileOptions` is no longer `Copy`.

- `Runtime.make({ translate: { arrayBuffers: "preserve" } })` copies `ArrayBuffer`s as `ArrayBuffer`s in both
  directions across the JavaScript host boundary, including `StreamingResponse.arrayBuffer()`. The default still
  copies them as `Uint8Array`s.

- `limits.maxValueDepth` defaults to 256, the most it may be, instead of 32, in both engines. Values nested 33 to 256
  levels deep now cross to and from the host and through `JSON.stringify`; set `maxValueDepth: 32` for the old limit.

- Opt-in erasable TypeScript stripping in the TypeScript engine: pass `{ typescript: true }` to `Runtime.make`,
  `execute`, `program`, `compile`, `parseProgram`, `experimental.session`, `experimental.restore`,
  `experimental.resume`, or `session.eval`/`session.program` to erase type-only syntax (annotations, `interface`,
  `type`, `as`, `satisfies`, `!`, generics, `import type`/`export type`, `declare`, type-only `namespace`, overload
  signatures, and class member modifiers) at compile time while keeping original line numbers and source slices.
  Non-erasable syntax with runtime meaning (`enum`, `namespace` with values, constructor parameter properties,
  decorators, `import x = require`, `export =`, and `<T>expr` assertions) fails at compile time with
  `UnsupportedSyntax` at its line. Snapshots and unloaded session islands record `typescript: true` on saved sources so
  TypeScript runs and sessions suspend, restore, and reload cleanly.

- The typed arrays: `Int8Array`, `Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`,
  `Float16Array`, `Float32Array`, `Float64Array`, `BigInt64Array` and `BigUint64Array`, beside `Uint8Array`, with the
  methods `Uint8Array` has (but the base64 and hex ones), as the Rust implementation has them. Views of any kind over
  one buffer see each other's writes, also after a resume. A host function gets a copy of the same kind, and a host's
  typed array comes in as one. `crypto.getRandomValues` takes any integer typed array, and `Buffer.copyBytesFrom` any
  typed array. `ArrayBuffer.isView` is true for every kind.

- Fix (`globalObject`, sessions): looking up a name the global object doesn't have (`typeof missing`, a failed read or
  assignment) no longer counts as a use of its binding. Before, a miss on a resident global object kept `trim()` from
  unloading it, so a host re-saved the whole object every cell, and made a fresh one look used (`lastUsedCell` > 0). A
  name it has, or an assignment it takes, still counts.

- Rust: `Limits::max_result_bytes` gives the run's result a limit of its own. Set, a result up to it comes back whole
  whatever `max_output_bytes` is, which then bounds the logs alone, and a larger one fails the run with the new kind
  `ResultLimitExceeded` ("The result is N bytes of JSON, over its limit of M bytes") instead of becoming a truncated
  string, with `LimitNames::max_result_bytes` naming the embedder's setting. Unset (the default), nothing changes: the
  result shares `max_output_bytes` with the logs, as in the reference. Saved with a run when set.

- Rust: an `ObjectLimitExceeded` or `StringLimitExceeded` stop has the location of the program line it happened on, as
  a thrown error has (`MemoryLimitExceeded` stays unlocated, as the reference's is). `Limits::names` (`LimitNames`) lets the embedder name the setting
  behind each limit, so the message says `raise max_objects.` where the setting is the embedder's; unset, the messages
  are as before. The names are host configuration: never saved, a resumed run takes the resuming runtime's.
  `OBJECT_BYTES` (64) and `STRING_BYTES` (16), what one object and one string count toward `max_heap_bytes`, are
  public, so an embedder can derive `max_objects` and `max_strings` from a byte budget.

- **Breaking (speed only):** the VM no longer warms up implicitly in the first run of a process. Call
  `await Runtime.warmup()` (in `psychoscript/effect`, the `Runtime.warmup` effect) once at startup: it runs the
  warm-up program on a scratch runtime of its own, off any run or session. A long-lived Bun host that skips it can run
  some programs 2-4x slower after it has run many others; nothing else changes.

- `globalObject` fix: a snapshot records the global object's name and `undeclaredAssignment` in
  `header.globalObject`. Restoring or resuming it on a runtime without the option uses that global object, where bare
  names used to stop resolving to it; a runtime whose option has another name or `undeclaredAssignment` fails with a
  `SnapshotError` (`This state was saved with globalObject { name: 'globalThis', undeclaredAssignment: 'create' }, but
  this runtime's is ...`), where a session used to get a second global object beside the saved one. A header whose
  name is a built-in global (`Math`), or names a global object the state has no binding for, fails with a
  `SnapshotError` too; only a state without `header.globalObject` gets a new global object made for it. Snapshots of
  runtimes without the option are unchanged.

- `globalObject` fixes: a one-shot run suspended without a global object (by a runtime without the option, or an
  earlier version) and resumed with it gets a new one, where reading an undeclared name used to fail with `The global
  object 'globalThis' isn't a plain object`; one whose binding of that name isn't a plain object, or that a host global
  shadows, fails to resume with a `SnapshotError`. A name an unloaded session global object doesn't have resolves without
  loading it: unloading records the object's own keys with the binding (saved in snapshots as `globalKeys`; older
  snapshots without it load the object as before). Restoring a state without `header.globalObject` drops recorded keys,
  since a version that doesn't save the header doesn't keep them up to date either. Closure writes are as fast as before
  0.17.1 again.

- Fix (sessions): a load from `SessionStore` that leaves the binding unloaded fails the cell with a `SnapshotError`
  (`Loading the session binding 'x' from the store left it unloaded, so the cell can't continue.`) instead of loading
  it again forever, and a run of loads the store answers at once (or from an `async` wrapper that settles in
  microtasks) yields to the event loop, so `timeoutMs` and abort signals still stop it. A cell that redeclares unloaded
  bindings loads them in batches of 16 concurrent reads and is prepared once more after, where it used to parse and
  compile again after each one (180 bindings: 0.5-3 s of a blocked event loop, now ~15 ms). Loading counts toward its
  `timeoutMs`: before each batch it checks its abort signal and deadline (so a cell whose parse and compile used up its
  time reads nothing), between batches it yields to the event loop, and a cell that expires while it's prepared again
  fails before it starts, so neither a store that answers at once nor one that never answers holds it past them.
  A store that throws for one read while another fails or is still pending fails the cell with every read observed (no
  unhandled rejection), and a read that settles later loads nothing. Reads a failed cell gave up on are never joined by
  a later fault, even while other cells keep the session busy: the next fault reads the store again. A cell after one that timed out on a store read that never settles reads the store again, where it
  used to wait on the same read.

- Rust (std modules): a call of a named import that starts a statement after a line with no semicolon
  (`const x = a()` then `b()`) is a statement of its own, as automatic semicolon insertion makes it in the reference and
  Node. The lowering rewrote `b()` to `(0, ns.b)()`, which went on from the line before as `a()(0, ns.b)()` and failed
  with "The called value is not a function".

- Snapshots write and read the bytes of an `ArrayBuffer` (and the typed arrays and `DataView`s over it) with the
  engine's `Uint8Array.prototype.toBase64` and `Uint8Array.fromBase64` where it has them: saving a session that holds
  8 MiB of bytes took about 1.5 ms instead of 75 ms on Bun 1.4.4. The text is the same, so snapshots and the format
  don't change; engines without them use the old loop.

- A run that fails (a throw, a rejected `await`, a `TypeError`) hands its built-ins to the next run when it changed none
  of them and left no host work running, as a run that returns does. Before, every failed run dropped them, so the next
  run made new ones: about 150 µs where a reused set costs 4 µs. A failed run that changed a built-in still keeps its
  own.

- `globalObject` (runtime option, off by default): an ordinary object bound to a name such as `"globalThis"`, like
  Node's `vm.createContext` context object. A name no scope declares and no host global, built-in or session binding
  has is looked up among its own data properties: after `globalThis.x = 1`, `x` reads 1, `typeof x` is `"number"` and
  `x = 2` sets it. Assigning a name it doesn't have still fails with `Unknown identifier`, or adds it with
  `undeclaredAssignment: "create"`; `properties` gives what it starts with, as JSON. Bare names don't reach its accessor
  properties. A run makes it when it starts and saves it with its state. A session makes it once, as a `const` binding
  saved with the session that no cell may declare again; restoring a session that already has a binding of that name
  takes it as the global object when it holds a plain object (a host's seeded `const globalThis = {}`), and fails
  otherwise. Without the option nothing changes, and snapshots keep their format. Rust: not supported yet;
  `Runtime::global_object` panics with "globalObject isn't supported by the Rust engine yet."

- Rust: the caps on live objects (2,000,000), live strings (4,000,000) and array length (10,000,000) are
  `Limits::max_objects`, `Limits::max_strings` and `Limits::max_array_length`, with those defaults. A run past the
  first two stops with the new kinds `ObjectLimitExceeded` and `StringLimitExceeded`, whose messages name the limit,
  its value and the live count; before, both ended as `ExecutionFailure` "Execution exceeded its memory limit.",
  whatever `max_heap_bytes` allowed. Array length still throws the reference's `RangeError`.

- Syntax errors name the unexpected token as V8 does (`Unexpected token '}'`, `Unexpected identifier 'name'`,
  `Unexpected string`, `Unexpected end of input`) where they used to say only `Unexpected token`, and every located
  `ParseError` ends with the source there: the line before and the error's line, numbered, with a `^` under the
  column, and a line longer than 120 characters cut to the 120 around it. Runtime failures are unchanged.

- Fix: a write inside an object held in a host global array (`seed[0].n = 7`) is saved. Host arrays' elements are
  now named like their properties, so the write marks the element changed; before, a snapshot saved the array by name
  and restoring it brought back the original element.

- Fix: writing an element of a built-in or host global array by a number index (`seed[0] = 7`) now marks it changed,
  so a snapshot saves its contents. Before, the array was saved by name and restored with its original elements; a
  string index (`seed["0"]`) already worked.

- Sessions (experimental): a session snapshot's `header.session.storeKeys` lists every `SessionStore` key it
  references, and a suspended one's `header.session.runIds` the run ids of its cells. A host can keep the right blobs
  and find a suspended cell's run without reading the records or calling `session.bindings()`. Snapshots keep their
  format.

- A snapshot's build id no longer includes the package version: it is only the hash of what restoring depends on (the
  format, opcodes, frame modes, compiler version, prelude and helper bytecode, static intrinsic names, and the codec's
  shape, which now also covers which classes save their properties, anchored classes and error classes). A release that
  changes none of them restores the last one's snapshots instead of refusing them as another build. Ids from earlier
  releases (`<version>+<hash>`) still don't match, so this release reads none of them.

- Sessions (experimental): `session.trim(options?)` unloads the groups of bindings that sharing state ties together
  when none of their bindings was used in the latest `idleCells` cells (default 1) and they're estimated at
  `minBytes` encoded bytes or more (default 16 KiB); `all: true` unloads every group that can be. It returns the
  groups it unloaded with their encoded bytes, the idle groups kept because a binding in use shares them, and how many
  groups were loaded back since the last call. A call with no newly idle binding doesn't walk any value, and a group
  kept for a binding in use isn't tried again until that binding is idle too. Also on `psychoscript/effect`.

- Sessions (experimental): `session.bindings()` entries have `lastUsedCell`, the latest cell that read or wrote the
  binding as it ran (`typeof` and closures made in earlier cells included), saved with the session; `lastCell` still
  counts a cell that only names the binding. Snapshots keep their format.

- **Breaking:** a suspend fails with a `SuspendError`, leaving the run running, while the state it would save still
  reaches a `StreamingResponse`, its body, or a reader or iterator taken from it, and the body can still deliver data.
  It used to save the response as lost, so the resumed run lost the body. Whether the program still holds the response
  is what the snapshot reaches, not what the host's collector freed, so a response the program dropped never blocks;
  nor does one whose body the program saw end: read with a body method, read to `done` with a reader or `for await`,
  or cancelled. An idle `session.save()` still saves a held response as lost (using it after a restore throws): it is
  a checkpoint of a session that goes on running with the live response, and failing it would keep an older snapshot.
  Rust: the same, with the same message.

- Runtimes share the built-ins runs hand on: a run of a new `Runtime` starts from the built-ins any earlier run in the
  process left as made, instead of making them again (about 0.12 ms of a 0.13 ms short run). It still gets its own
  runtime's limits, host globals and options, and sees nothing of the earlier run. The process keeps at most 8 idle
  sets, where each runtime kept 8 before.

- `translate: { functions: "source" }`: a program function inside a host call's argument crosses as its text, the
  string `fn.toString()` gives, instead of failing the call or being left out. A host namespace's function is left
  out, and the run's result leaves functions out as under `"drop"`. Rust: `TranslateFunctions::Source`.

- `String(fn)`, `` `${fn}` `` and the other conversions of a function to a string give the same text as `fn.toString()`,
  as in JavaScript, instead of `"[object Function]"`: `[fn].join()`, `new Error(fn).message` and `o[fn]`'s key
  too. A program's own `fn.toString` is still not called.
- `script.globals`: the sorted global names a compiled program reads or assigns, without names only read by
  `typeof`. A host can check them before keeping a program to run later.

- `Host.fn`'s `idempotent` option (Promise and Effect APIs) may be a predicate: `idempotent(args)` decides once, when
  the call is queued, whether that call can be interrupted by a suspend and called again on resume. A throwing
  predicate, or one that doesn't return `true`, leaves the call not idempotent; the saved call keeps the decision.
- A `Buffer` holds at most 10,000,000 bytes, as a `Uint8Array` does: `Buffer.alloc`, `allocUnsafe` and
  `allocUnsafeSlow` past it throw `RangeError: The argument 'size' is invalid`, and `Buffer.concat` or `Buffer.from`
  past it `RangeError: Invalid array length`. Before, one call could allocate any amount of host memory.
- `require` and `import` of a name that is an `Object.prototype` key (`constructor`, `valueOf`, `toString`, ...)
  fail with `Cannot import` like any unknown module, instead of returning a host value.
- `Host.fn(..., { source })`: the `name` and `length` the program sees come from another function, so a wrapper
  keeps the name and length of the function it stands for.
- `Host.observe(value, { before, after })` (Promise and Effect APIs): hooks around every call of a `Host.Fn`,
  `Host.DurableFn`, `Host.Namespace` or plain JS function. `before` runs first, and a throwing or failing `before`
  stops the call. `after` runs once, when the value the function gave (or the Promise, Effect or `HostWork` it
  returned) has ended, with `success`, `failure` or `interrupted`; a suspend fires it not at all. A durable
  function's `before` runs once, before `start`, and never on a resume; `after` runs when `wait` ends, or when
  `cancel` ends a real abort that `wait` did not report, and a `start` stopped by a suspend reports neither; a phase
  stopped before its `before` finished reports nothing either. Within
  a run the durable call's `before` and `after` get the same `Host.ObservedCall`; a run resumed in a fresh runtime
  has no `start`, so its `after` gets a new object with the same `key` and `args`. A namespace observes whatever
  `resolve(path)` gives (a `HostFailure` passes through), and function members of properties are observed too, with
  their key appended to the path. A plain JS function is lowered as a plain host global is (sync, taking functions,
  keeping its name and length). The observed value keeps its kind and options, `Host.observe(fn, {})` is `fn`, and its calls receive
  `args` and a `path`. In the Promise API `Host.ObservedCall` carries no `context`, so hooks cannot see the run's
  opaque context; the Effect API's `Host.ObservedCall` still has it. `Host.Observed` is the value `observe` returns
  (a union argument is observed as a union), and in the Effect API `Host.ObserveHooks<R1, R2>` lets `before` and
  `after` need different services. In the Promise API a sync function with sync hooks stays synchronous.
- `translate: { functions: "mark" }`: a program function inside a host call's argument, or in the run's result,
  crosses as `Host.functionMarker`, which the host can detect but not call, instead of failing the call or being left
  out. A host can't give a marker back to the program.
- `limits.maxValueDepth`: how deep a value may nest where it crosses to or from the host and in `JSON.stringify`; 32
  by default as before, at most 256. A saved run keeps its depth.
- **Breaking:** `runtime.compile(code)` gives a `Script`, as `{ ok: true, value }` like a run's `Result`, and a
  `Script` has its syntax tree as `script.ast` (the tree `parseProgram` gives), so a host that walks a program before
  running it no longer parses it twice. To migrate: `Compiled` is now `Script`, and `result.compiled` is
  `result.value`. `execute` and `program` take `string | Script`.
- `DataView`: get and set every integer, float and BigInt type in either byte order, over part of an `ArrayBuffer`
  whose other views see its writes. It round-trips through a suspend and resume.
- A failed run's diagnostic message reads as Node prints an uncaught error: `name: message` and the program's stack,
  as `err.stack` gives it (`Error: edit failed\n    at <program>:2:9`), in place of a `(line 2, col 9)` suffix. This
  holds for psychoscript's own errors, syntax errors, uncaught throws (a value that is not an Error reports as
  `Uncaught 42` and the stack of the throw, in place of `Uncaught: 42`) and failed host calls, which report as
  `Error: <message>` and keep their `kind`; and for unhandled rejection warnings. `location` is the stack's innermost
  frame, now also for uncaught throws and failed host calls. `formatLocation` gives the `    at <program>:line:col`
  line.
- `stack` lists `at async` frames for the async functions awaiting the one an error was made in, as V8 does, and a
  built-in's or host function's failure has the program's whole stack, not one line.
- A runtime hands its built-ins from one run to the next when the earlier run changed none of them, returned, and left
  no host work running, so a short run no longer makes them again (about 0.1 ms of a 0.2 ms run). Everything else is
  still made for each run. Runs of the same source text share its parse and bytecode. `Runtime.make({ reuse: false })`
  makes the built-ins for every run.
- `Runtime.make({ engine })`: `"jsc"`, `"v8"` or `"spidermonkey"`, a speed hint naming the JavaScript engine
  psychoscript runs on. It picks how the VM warms up; without it Bun is taken as JavaScriptCore, Node and Deno as V8,
  and anything else is guessed from `Error.stack`. On Bun, a process that has run many different programs no longer
  runs later ones 2–4× slower (classes, method calls and getters were the worst).
- Runs in browsers: Chrome and Edge ≥ 140, Firefox ≥ 134 and Safari ≥ 18.2, from a secure context. Between time slices
  a run yields with `setImmediate` where there is one and a `MessageChannel` message elsewhere (`setTimeout(0)` waits
  at least 4 ms per slice).
- A BigInt lies in [-2^N, 2^N) for N = 2^20 − 64, so every value fits the 2^20 bits Firefox and Safari allow, and a
  run gets psychoscript's `RangeError` (`Maximum BigInt size exceeded`) where those engines would throw their own. A
  larger BigInt literal now fails to parse with that `RangeError` instead of throwing when it runs.
- Running out of host stack while compiling is `Execution exceeded the maximum nesting depth.` in Firefox too, and
  `+Symbol()` throws the same `TypeError` in every engine.
- `Function.prototype.toString` returns a program function's source text as written: an arrow or `function` as is, a
  method or accessor from its name, a class as its whole `class … {}`. Built-in, bound and host functions return
  `function name() { [native code] }`. A host can now keep a function a program hands it as text.
- `ArrayBuffer`: the constructor, `byteLength`, `slice`, `ArrayBuffer.isView`, and the `resizable`, `maxByteLength`
  and `detached` accessors. `Uint8Array` and `Buffer` sit on real `ArrayBuffer`s: `.buffer` works,
  `new Uint8Array(arrayBuffer, offset, length)`, `subarray` and `Buffer.from(arrayBuffer, offset, length)` view its
  memory, and views over one buffer share its memory and its identity, also across a suspend and resume.
  `TextDecoder.decode` takes an `ArrayBuffer`. A host function gets a program `ArrayBuffer` as a `Uint8Array` copy of
  its bytes; host `ArrayBuffer`s still come in as `Uint8Array`s. Snapshot format 4: saved runs from earlier builds
  don't resume.
- `JSON.parse` given an object or array, which is already parsed, returns it unchanged instead of parsing its text
  (`"[object Object]"`, or the array's elements joined). Other non-string values are parsed as before.
- A default `sort()` or `toSorted()` over numbers and BigInts only is numeric: `[10, 9, 1].sort()` is `[1, 9, 10]`,
  not JavaScript's `[1, 10, 9]`, and `[10n, 9n, 1n].sort()` is `[1n, 9n, 10n]`. Any other mix of elements keeps the
  string order.
- A default `sort()` or `toSorted()` that would compare a plain object, class instance or other object without a
  useful string throws a `TypeError` at the call asking for a comparator, instead of sorting by
  `"[object Object]"`. Arrays, Dates, RegExps, URLs, URLSearchParams, Uint8Arrays, Buffers and Errors still sort by
  their strings, so `Object.entries(o).sort()` sorts by key.
- `new URLSearchParams(1n)` is `"1="`, as in JavaScript, instead of a `TypeError`.
- `Uint8Array.prototype.byteLength` and `byteOffset`. They were `undefined`, so code that sized bytes with
  `byteLength` (such as a `fetch` response's `arrayBuffer()`) got no size.
- RegExp: `RegExp(re)` without `new` returns `re` when its `constructor` is `RegExp`; match results always have `groups`, and group objects (including
  `indices.groups` and the replace callback's groups) have a null prototype; `RegExp.prototype.source`/`flags`/flag
  getters read as on an empty pattern instead of throwing.
- `Number.prototype.toLocaleString` and `BigInt.prototype.toLocaleString` honor their locales and options through
  the host's Intl instead of ignoring them, and `Array.prototype.toLocaleString` passes both on to each element.
- Uint8Array: `toSorted`, `toReversed`, `with`, `copyWithin`, `setFromBase64`, `setFromHex`, array-like sources, and
  fractional lengths. Buffer: inherits Uint8Array's statics, `of`, `copyBytesFrom`, the `readUint*`/`writeUint*`
  aliases, and `from(bytes, offset, length)` copies the whole input as Node does. `TextEncoder.prototype.encodeInto`.
- `Symbol.toPrimitive` and `Symbol.toStringTag` work, and symbols have `Symbol.prototype`, `description`, and
  `toString` (`"Symbol(Symbol.iterator)"`).
- BigInt: literals, arithmetic, `BigInt()`, `BigInt.asIntN`/`asUintN`, the prototype methods, and Buffer's 64-bit
  `readBigInt64*`/`writeBigInt64*` methods. A BigInt is capped at
  2^20 bits and cannot cross to the host; `JSON.stringify` throws on one unless the program defines
  `BigInt.prototype.toJSON`. Snapshots keep BigInts.
- `String.prototype.matchAll` returns an iterator instead of an array; `String.raw` accepts a string `raw`; and
  `Object.keys`/`values`/`entries`/`assign`/`hasOwn`, object spread and `for...in` index a string by UTF-16 code unit.
- Promises: `Promise.try(nonFunction)` returns a rejected promise instead of throwing, and `new Promise` accepts bound
  functions as executors.
- `Array.fromAsync`; a `JSON.parse` reviver gets its third argument (`{ source }` for primitives); and
  `Array.prototype.toString` calls the receiver's `join`, as in JS.
- Object: `Object.fromEntries` accepts any entry value, `hasOwnProperty`/`propertyIsEnumerable` accept primitive
  receivers, own-property checks apply ToPropertyKey to object keys, `Object.prototype.toString` reports Math, JSON,
  crypto, TextEncoder/TextDecoder, symbols and async/generator functions, and `Object.getOwnPropertySymbols` exists.
- A `StreamingResponse` now has `type`, `clone()` and `reader.closed`; `blob()`, `formData()` and the body's `tee`,
  `pipeTo` and `pipeThrough` throw a TypeError instead of being undefined.
- Console: nested `undefined` prints as `undefined` (not `null`), `console.table` shows a table holding a function
  instead of `[opaque reference]`, and `console.assert`/`count`/`countReset`/`group`/`groupCollapsed`/`groupEnd`/
  `trace`/`time`/`timeLog`/`timeEnd` exist.

## 0.2.1

- `psychoscript/effect`: a plain function the host gives the program (inside a host function's result, such as a
  method of a returned object, or among the globals) may return an Effect again, as in 0.1; it runs with the run's
  services and the same failure mapping as a `Host.fn`'s Effect.
- The program sees a `Host.fn`'s own `name` and `length` again, not those of a wrapper.

## 0.2.0

**Breaking.**

- The root API is Promise-based: `runtime.execute`, `program.run`, `program.suspend` and `runtime.resume(...).run`
  return Promises, and host functions return values or Promises.
- The Effect API moved to `psychoscript/effect`. To migrate, change `from "psychoscript"` to
  `from "psychoscript/effect"`; nothing else changes.
- `effect` is now an optional peer dependency, needed only for `psychoscript/effect`.
- Host calls get `call.signal`, aborted when the run stops or a suspend interrupts the call.
- Aborting `execute(code, { signal })` or `run({ signal })` rejects with a `DOMException` named `"AbortError"`.
- A sync host function that returns a Promise now sees its signal abort when the run stops.

- Errors have a V8-style, non-enumerable `stack`: `name: message` and up to 10 `at fn (<program>:line:col)`
  frames, taken when the error is made and kept across a suspend and resume.
- Array destructuring, spread, `for...of`, `yield*`, `Array.from` and other iterable intake honour a program's
  replacement of `Array.prototype[Symbol.iterator]`, the built-in iterators' `next`, or an array's own
  `[Symbol.iterator]`. Runs that never replace them keep iterating arrays directly; the choice survives a
  suspend and resume. A default derived constructor passes its arguments on without iterating them.

## 0.1.0

First release.

- A confined JavaScript interpreter: strict-mode programs compiled to bytecode, with no ambient I/O, `eval` or
  prototype mutation, and a standard library covering the core built-ins plus `URL`, `Headers`, `Uint8Array` and
  `Buffer`.
- `Runtime.make` runs programs against host functions (`Host.fn`, `Host.durableFn`, `Host.namespace`) in Effect.
- Runs can be suspended, saved with `toBytes`, and resumed with `fromBytes` in another process of the same build.
- Time and output limits, and fixed caps on strings, arrays and pending promises.
