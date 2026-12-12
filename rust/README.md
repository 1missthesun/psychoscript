# psychoscript (Rust)

A Rust implementation of psychoscript: the same confined, JavaScript-like language as the TypeScript package in `src/`,
which is its reference. Programs run in a bytecode VM written in pure Rust, with no Bun, Node or other JavaScript
engine at build or run time, and reach only the host functions the embedder gives them.

Against `dev`'s TypeScript: 34x faster to start, 4.3x faster per program on a 429-program corpus, 2.0x on the bench
programs ([`bench/TYPESCRIPT.md`](https://github.com/anomalyco/psychoscript/blob/dev/rust/bench/TYPESCRIPT.md)).

## Use

```rust
use psychoscript::{HostFunction, HostValue, Limits, Runtime};

let runtime = Runtime::make()
    .globals(|_run| [("double", HostFunction::new(|args, _| HostValue::from(args[0].as_f64().unwrap_or(0.0) * 2.0)))])
    .limits(Limits { timeout_ms: Some(5_000), ..Default::default() });
let outcome = runtime.execute("return double(21)");
```

The API is the Rust form of `src/index.ts`; host work is a `Future` instead of an Effect, and values cross the
boundary as copies (`HostValue`, with strings as lossless `HostString`s), except typed arrays.

Programs always have `ArrayBuffer` and the other standard typed arrays besides Uint8Array (`Int8Array`,
`Uint8ClampedArray`, `Int16Array`, `Uint16Array`, `Int32Array`, `Uint32Array`, `Float16Array`, `Float32Array`,
`Float64Array`, `BigInt64Array`, `BigUint64Array`), set up only when a program uses them. An `ArrayBuffer` or a typed array other than
Uint8Array crosses as `HostValue::TypedArray(TypedArray)`. A synchronous
host function borrows the program's own bytes for the duration of the call, with no copy: read them in place with
`with_bytes(|bytes: &[u8]| ..)` (for instance to upload them to a GPU) or write them with `with_bytes_mut`; `kind()`,
`len()` and `byte_len()` describe the view. Once the call returns the handle is empty. An async or durable host
function gets a copy, as the program runs on meanwhile. Return `TypedArray::new(TypedKind::F32, bytes)`, which takes
the `Vec<u8>` without copying and gives it to the program, or a handle the same call got, which is the program's buffer
again. Elements are little-endian. Inside the run, a typed array's bytes are a heap object its views reference by id,
so element access takes no lock.

```rust
use psychoscript::{HostFunction, HostValue, TypedArray, TypedKind};

let upload = HostFunction::new(|args, _| {
    if let Some(HostValue::TypedArray(t)) = args.first() {
        t.with_bytes(|bytes| queue_write_buffer(bytes)); // no copy
    }
    HostValue::Undefined
});
let mesh = HostFunction::new(|_, _| HostValue::TypedArray(TypedArray::from_f32(&[0.0, 1.0, 0.5])));
```

| Reference (`src/index.ts`) | Rust (`crates/psychoscript/src/lib.rs`) |
|---|---|
| `Runtime.make({ globals, modules, limits, translate })` | `Runtime::make().globals(..).modules(..).limits(..).translate(..)` |
| `Host.fn`, `Host.durableFn`, `Host.namespace` | `HostFunction`, `DurableFunction`, `Namespace` |
| `Host.fail`, `Host.missing` | `Failure::new`, `Failure::missing` |
| `properties` of `Host.fn`, `Host.durableFn` | `HostFunction::properties`, `DurableFunction::properties` |
| `runtime.execute`, `runtime.program`, `runtime.compile`, `runtime.resume` | `execute`/`execute_async`, `program`, `compile`, `resume`/`resume_bytes` |
| `toBytes`, `fromBytes` | `to_bytes`, `from_bytes` |
| `limits.timeoutMs`, `limits.maxOutputBytes`, `limits.maxValueDepth` | `Limits::timeout_ms`, `Limits::max_output_bytes`, `Limits::max_value_depth` |
| a host tag's `strings.raw` | `Call::raw_strings` |
| `translate: { functions, promises }` | `Translate { functions, promises }` |
| `Host.functionMarker` (`functions: "mark"`) | `HostValue::FunctionMarker`, `Data::FunctionMarker` |
| an `AbortSignal` | dropping the future or the `Program` |

## Differences from the TypeScript implementation

Only Rust has:

- A heap cap and live heap size: [`Limits::max_heap_bytes`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs), measured in the size model of [`heap.rs`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/heap.rs); over it, `MemoryLimitExceeded`. [`Run::heap_bytes`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs) returns the last measured reachable bytes of a live run without the `gc-stats` feature. It is measured under `max_heap_bytes`, or without a cap at the run's waits for the host with `Runtime::measure_heap(true)`; otherwise `None`. A run that drops much of its heap without allocating keeps reporting the old size until it allocates again.
- CPU-time budgets: [`Limits::clock`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs) `Clock::ThreadCpu` for `timeout_ms` (also [`thread_clock`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/thread_clock.rs) for hosts).
- The interpreter slice: [`Limits::slice_ms`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs), the longest stretch between awaits of the host; past it, `SliceExceeded`.
- A configurable source size limit: [`Limits::max_source_bytes`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs), defaulting to [`DEFAULT_MAX_SOURCE_BYTES`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/compiler.rs) (256 KiB).
- A result limit of its own: [`Limits::max_result_bytes`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs). Set, the result comes back whole up to it and a larger one fails the run with `ResultLimitExceeded` (with [`LimitNames::max_result_bytes`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs) naming the embedder's setting in its message), while `max_output_bytes` bounds the logs alone; unset (the default), the result shares `max_output_bytes` with the logs and is cut into a string, as the reference does.
- Caps on what a run holds live: [`Limits::{max_objects, max_strings, max_array_length}`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs), by default 2,000,000 objects, 4,000,000 strings and arrays of 10,000,000 elements (buffers of 8 times that in bytes), each at most [`LIMIT_CEILING`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/vm.rs). Past the first two, `ObjectLimitExceeded` and `StringLimitExceeded`, whose messages name the limit and the live count; past the third, the `RangeError` the reference throws. They count, `max_heap_bytes` sizes: a run is bound by both; with `max_objects = max_heap_bytes / OBJECT_BYTES` plus headroom for base/built-in/boot objects (and `STRING_BYTES` for strings) the byte limit is the one that binds. An object or string limit stop is located at the program line it happened on, and `Limits::names` ([`LimitNames`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs)) names the embedder's setting in its message.
- A deterministic step budget: [`Limits::max_steps`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/diagnostic.rs), counted from the start of a run, of a session's call or of a live session's entry, and kept across a suspend and resume; past it, `StepExceeded`. Unset (the default) it costs the interpreter's loop nothing.
- Per-entry limits on a live session: [`LiveSession::enter_with`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/live_session.rs) runs one entry under the limits it is given (its timeouts, slice and step budget counted from the entry, and its heap limit enforced for the entry) and gives the session its own back afterwards, whether the entry returns or panics. Invalid limits are refused with a `Diagnostic` rather than a panic.
- A compile stack budget: [`Runtime::compile_stack_bytes`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs) sets the native stack compiling a program or module in place may use (512 KiB by default); a program nested beyond it compiles on a helper thread, or fails with `ExecutionFailure` on `wasm32` where no helper thread can be spawned.
- Located host errors: [`HostError::located`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/host_function.rs) (`HostValue::Located`), caught as a standard error at the call, with the host error's own fields.
- The program's own lines: [`Runtime::program_lines`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs); an error raised in the host's code around them (a prelude), or by a host function called from there, is located at the nearest frame of the program, as is [`Call::location`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/host_function.rs).
- Always-on typed arrays: `ArrayBuffer` and every standard typed array besides Uint8Array, as [`HostValue::TypedArray`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/host_function.rs): lent without a copy to sync host functions, copied for async and durable ones.
- Direct host functions: [`HostFunction::direct`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/session.rs) gets the program's own values, with no copy, through the call's `HostCtx` (read, write and call as the program does: getters and setters run, frozen objects refuse; a typed array's bytes in place) and returns its value or what it throws. The values are the call's only: nothing collects the heap during a host call, and a `Val` can't outlive it. It is a synchronous host call (its time is the host's, a suspend is refused while it runs), and runs where the run computes, which for a run driven as a future may be its worker.
- Sessions: [`Runtime::session`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/session.rs) runs a program whose top level returns an object of functions and keeps the run; `Session::call(name, args)` runs one as a run runs (its limits from the call, async host calls driven, its value crossing back as an `Outcome`), with the program's state kept from call to call. A failure that ends a run leaves the session failed. `Session::save` gives the state between calls as a suspended run's, and `Runtime::restore_session` continues it, also in another process of the same build.
- Host-items objects: `HostCtx::host_items(proto, get, set)` makes an object whose keys missing from it and its prototypes are the host's: reading one calls `get(key, computed)`, writing one calls `set(key, value, computed)` (without `set`, writes make own properties), with the object as `this` and the key's text. `get` is called from the read, so `Call::location` and a `stack` made in it are at the read. `computed` is `false` for dot access (`items.name`) and `true` for a bracket key (`items["name"]`, `items[0]`, `items[expr]`), so a host can serve the two differently. `HostCtx::host_items_with_delete(proto, get, set, delete)` adds a `delete` hook: deleting a missing non-symbol key calls `delete(key, computed)` with the object as `this`; a truthy result deletes the key, a falsy one throws `TypeError`, and an error it throws propagates. Deleting a missing non-symbol key without a `delete` hook fails deletion with `TypeError` (PsychoScript is always strict mode). A symbol key is never the host's, and an own property or symbol key deletes normally with or without the hook. It gives keyed and indexed access to a host's collections (`items["name"]`, `items[0]`) where a `Proxy` would otherwise be needed; its own properties, prototype, JSON and crossing behave as an ordinary object's, and it survives suspend and resume.
- Precompiled named modules: [`Runtime::compile_module`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs) compiles a synchronous named module once into an immutable, `Send + Sync` [`CompiledModule`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/run.rs) to run in any session via `Session::eval_compiled` / `Session::eval_module` or from a direct host function via `HostCtx::eval_compiled` / `HostCtx::eval_module`. Functions from named modules report per-module `file:line:col` stack traces (and `Call::location`) and `Function.prototype.toString` slices each module's own source. Loaded modules and their source metadata survive `Session::save` / `Runtime::restore_session` and suspend/resume snapshots.
- Lazy built-in groups: [`LAZY`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/builtins/mod.rs) sets up `RegExp`, `Date`, the typed arrays and the other groups only when a program uses them.
- Optional `locale` feature (`default = ["locale"]`): disable it with `default-features = false` to drop ICU4X's compiled CLDR tables (~5 MB) in lean embedded or `wasm32` builds. With `locale` off and no provider of the host's (below), `locales` and `options` are ignored: `Date.prototype.toLocale*String` returns UTC ISO-8601 strings (`YYYY-MM-DDTHH:mm:ss.sssZ`, date slice, or time slice, or `"Invalid Date"`), `Number`/`BigInt.prototype.toLocaleString` use decimal `toString`, and `String.prototype.localeCompare` compares NFC-normalized UTF-16 code units.
- A pluggable locale provider: [`Runtime::locale`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs) sets the [`LocaleProvider`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/locale.rs) (`Send + Sync`) that formats dates for `toLocale*String`, numbers and BigInts for `toLocaleString`, and compares strings for `localeCompare`, in place of the default: `IcuLocale` with `locale`, `FallbackLocale` (the fallbacks above) without it. PsychoScript still reads and validates the locales and options and throws their errors, as with `locale`, so the provider gets the locale tags and the resolved options as plain Rust data and only formats or compares; it checks `timeZone` itself (PsychoScript's zone data checks it only for the defaults), and an `Err` it returns, for what only it can know, is thrown as a `RangeError`. It is host configuration like the globals, not saved with a run. A `wasm32` host without `locale` can hand them to the browser's `Intl` through `wasm-bindgen` (`js_sys::Intl::DateTimeFormat`, `NumberFormat`, `Collator`, or `toLocaleString` on a `js_sys::Date`), turning each option back into its `Intl` name.
- Value labels, behind the crate's `labels` feature: [`Runtime::labels`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs) turns them on with a hook. A host function's result can carry labels ([`HostValue::Labeled`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/host_function.rs)), what the program computes from it carries them too, they reach host functions on their arguments, and a labeled value that would decide control flow (a branch, a loop, a key, a callee, a throw) asks the hook, which allows it or throws a located, catchable failure. With `Runtime::derivations`, the hook of a host that picks some labels is also asked about each value an operation derives from them, and can give the value itself or stop the program at the operation. Labeled values survive suspend and resume. See [LABELS.md](LABELS.md).
- Owned runs that stay on the calling thread: [`Runtime`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/runtime.rs) clones cheaply, [`Program`](https://github.com/anomalyco/psychoscript/blob/dev/rust/crates/psychoscript/src/program.rs) holds a clone so it is `'static`, and `Runtime::offload(false)` keeps a run driven as a future on the thread that polls it, without starting a worker thread, so CPU time counts there.

Only TypeScript has:

- [`parseProgram`](https://github.com/anomalyco/psychoscript/blob/dev/src/runtime/execute.ts), the program's ESTree AST; Rust's `Runtime::compile` only reports its errors.
- [`formatLocation`](https://github.com/anomalyco/psychoscript/blob/dev/src/runtime/model.ts) and [`moduleName`](https://github.com/anomalyco/psychoscript/blob/dev/src/runtime/modules.ts), two small exported helpers.
- Date's locale formatting through the host's ICU4C: Rust uses ICU4X, with [recorded differences](https://github.com/anomalyco/psychoscript/blob/dev/rust/conformance/date-locale.differences.json) (see Parity).
- Number and BigInt `toLocaleString` through the host's `Intl.NumberFormat`: Rust formats the decimal style with ICU4X,
  with [recorded differences](https://github.com/anomalyco/psychoscript/blob/dev/rust/conformance/number-locale.differences.json),
  and refuses with a RangeError what it doesn't format: `style` `"percent"`, `"currency"` or `"unit"`, and `notation`
  `"scientific"`, `"engineering"` or `"compact"` (so `currency`, `currencyDisplay`, `currencySign`, `unit`,
  `unitDisplay` and `compactDisplay` only take effect in TypeScript; Rust validates them and leaves the decimal style as
  it is).
- The `globalObject` runtime option (an object whose own properties names no scope declares fall back to). Rust's
  `Runtime::global_object` panics with "globalObject isn't supported by the Rust engine yet." until it is ported.
- A host failure thrown inside a built-in the reference writes as bytecode with handlers (`Map.prototype.forEach`, the
  iterator helpers) becomes an ordinary error there; Rust's native built-ins keep its host kind.

## Commands

Run from `rust/`, after `bun install` at the repository root:

```sh
cargo fmt --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace                                         # includes every conformance recording
cargo test --locked -p psychoscript --no-default-features --test locale_fallback
                                            # on a Mac: --features psychoscript-gpu/metal (its GPU tests, else Vulkan)
PSYCHOSCRIPT_ROUNDTRIP=1 cargo test --locked -p psychoscript-bench --test conformance
bash test262/run.sh                                                     # test262, both ways
bash bench/compare.sh                                                   # against the reference, writes bench/RESULTS.md
```

After a change to the TypeScript reference, regenerate the recordings and commit them with the Rust change that makes
them pass:

```sh
bun conformance/generate.ts && bun conformance/host.ts && bun conformance/boundary.ts && bun conformance/streaming.ts
bun conformance/date-locale.ts # the Date locale matrix, its expected output and its differences from ICU4X
bun conformance/number-locale.ts # the same for Number and BigInt toLocaleString
```

## Parity

Apart from the differences above, Rust matches `dev`'s TypeScript. The expectations for that come only from the
reference, never from hand:

- `conformance/cases/*.js` → `.json` (`generate.ts`), replayed by `bench/tests/conformance.rs`, also in round-trip mode,
  which saves and restores every run at each host stop and loop or call slice.
- `conformance/host.json` (`host.ts`), `boundary.json` (`boundary.ts`) and `streaming.json` (`streaming.ts`), replayed
  by `crates/psychoscript/tests/`.
- Rust-only features have no reference: their expected results are written in Rust's own tests
  (`crates/psychoscript/tests/heap.rs`, `clock.rs`, `typed.rs`, `host_recording.rs`, `value_depth.rs`, `session.rs`; the programs
  of `tests/cases/*.js` also run in round-trip mode).
- test262, both ways: `test262/rust-skipped.txt` (fails here, passes in the reference) and `test262/reference-gaps.txt`
  (passes here, fails in the reference) are empty and may only stay so.

CI (`check-rust`) runs fmt, clippy and the tests without the GPU tests; `ci.yml` fails when the four TypeScript-only
generators leave a diff. The GPU tests run locally, not in CI. test262 runs on demand, through the `test262-rust`
workflow. The cases marked `@platform "linux"` depend on the system libm and are recorded only on Linux.

The collector has two stress modes, for a change to the VM, the collector or a built-in that keeps values
(`bench/GC.md`). Neither is part of a default run:

```sh
PSYCHOSCRIPT_GC_STRESS=1 cargo test --locked --workspace              # a cycle all the time, in tiny steps: barriers
PSYCHOSCRIPT_GC_STRESS=1 PSYCHOSCRIPT_ROUNDTRIP=1 cargo test --locked -p psychoscript-bench --test conformance
PSYCHOSCRIPT_GC_STRESS=whole bash test262/run.sh                      # a whole collection at every safe point: roots
PSYCHOSCRIPT_GC_STRESS=whole:61 cargo test --release --locked --workspace   # at every 61st, where every one is too slow
```

Known differences:

- A saved state resumes only in the implementation and build that saved it: the snapshot formats differ.
- A `DataView` reaches a host function as the typed arrays do, a `HostValue::TypedArray` (`TypedKind::DataView`) lent
  without a copy to a sync one; the reference passes a `Uint8Array` copy of its bytes.
- Date's `toLocaleString`, `toLocaleDateString` and `toLocaleTimeString` format any locale and `Intl.DateTimeFormat`
  options through ICU4X rather than the host ICU4C: the common cases — and every error kind and message — match, and
  the rest render ICU4X's closest output. The differences are recorded by `conformance/date-locale.ts` in
  `conformance/date-locale.differences.json` and pinned by `bench/tests/date_locale.rs`; among them: a two-digit year
  inside a date, numeric dates where a locale's `yMd` pattern differs from its short style, a standalone minute or
  second (ICU4X prefixes the hour), flexible day periods (`b`/`B`), and the CJK separators and zone names whose data
  differs from ICU's.
- Number and BigInt `toLocaleString` likewise, in the decimal style: every option the reference honours there (integer,
  fraction and significant digits, the rounding modes, increments and priority, `trailingZeroDisplay`, `useGrouping`,
  `signDisplay`, `numberingSystem`), and every error kind and message, match. `conformance/number-locale.ts` records
  the differences in `conformance/number-locale.differences.json`, pinned by `bench/tests/date_locale.rs`: NaN is
  `NaN` in every locale (ICU4X has no localized name for it), a numbering system other than the locale's keeps the
  locale's separators, and a few regions whose CLDR data is newer in ICU4X (`de-AT`, `fr-CH`, `bn-BD`).

## Known issues

- A regular expression's backtracking can't be interrupted: one match (`/(a|a)*b/` on a long run of `a`s) runs past
  `timeout_ms` and `slice_ms`, as in the reference. `regress` has no step budget; bound untrusted patterns or inputs.
- A saved state changed since it was saved is refused (its header holds a hash of it), but resuming doesn't validate a
  forged one in full and may panic (in safe Rust): store saved states as you would code.
- The run drops what a host gives it without recursing, at any depth, but a `HostValue` a host makes and drops itself
  drops recursively, like a `serde_json::Value`: one nested past about 10,000 levels is the host's to take apart.
- On wasm32, a run driven as a future that waits on a host call notices its timeout only when it is next polled.
- The round-trip conformance run (`PSYCHOSCRIPT_ROUNDTRIP=1`) failed once on a heavily loaded machine and didn't
  reproduce in 52 runs since; its quiet panic hook doesn't name the failing case.

## Design

- **Threading:** a run stays on the thread that drives it; as a future, compute past 1 ms moves to a worker of the
  run's own (unless `Runtime::offload(false)` keeps it on the calling thread) while host code is always handed back to
  the executor, in the same order. Under `execute_async`/`run_async`, a sync host function's `Returned::Block` future
  is polled cooperatively on single-threaded executors and `wasm32` (at all depths once offloaded; pre-offload, with
  `Runtime::offload(false)`, and on `wasm32` for normal JS calls, getters/setters, `toString`, callbacks, iterators,
  and JSON, falling back to `block_on` only for narrow re-entrant `run_depth > 1` calls such as `HostFunction::direct`
  re-entering JS). On wasm32, without threads, the run yields to its executor there instead, and a thread can't wait: a
  synchronous run waiting on host work that isn't ready, or a `Returned::Block` fallback there, ends in an
  `ExecutionFailure` saying so.
- **Memory:** an incremental, non-moving mark-sweep collector (`collector.rs`) frees what a run can no longer reach,
  at safe points only (`bench/GC.md`): a loop's back-edge, between frames (so between the calls a built-in makes
  of its callback too), after an instruction that may have allocated without bound, and between jobs.
  `Limits::max_heap_bytes` caps the most a run can reach at one time, in the size model of `heap.rs`: garbage
  never counts, since a measurement walks what the run can reach, and a value counts with the one made to replace
  it while both exist. The collector paces itself by slots, and a large array, string or byte array is one slot: so
  under a heap cap an allocation that makes a measurement due has the heap measured at the safe point after its
  instruction, where a run over its cap ends, and a measurement that finds half the cap allocated since the
  collector's last cycle has it collect, whole, there. What a run holds then stays within about twice its cap while
  it makes large garbage. Without a cap nothing counts bytes.
- **Time:** `Limits::timeout_ms` counts wall-clock time by default. With `Limits::clock: Clock::ThreadCpu` it counts
  the CPU time of the threads while they run the program (`cpu.rs`), so a loaded machine never times out a program
  that is only waiting for a core. Host work isn't counted. Synchronous host calls are left out by their wall-clock
  duration (two `Instant` reads, not the thread's clock), which can only count too little, never too much; the
  thread's CPU time with host calls ends the run at ten times the timeout, so what that misses stays bounded. Waits
  on host calls count on the wall clock, up to ten times the timeout. The check reads the thread's clock only when the
  wall time since its last reading could have used up the budget. `Limits::slice_ms` bounds each stretch between
  awaits of the host the same way, also leaving out host calls, and stops the run with `SliceExceeded`, so a host
  needn't watch the run from outside. A suspend saves how far the stretch in progress had gone, and under `ThreadCpu`
  the CPU time with host calls and the waits, so a resume goes on from there instead of starting them again. Under `ThreadCpu` a stretch's CPU time is measured from when it has run a
  sixteenth of the slice, so it may run up to that much past it. On wasm32 the clocks are `performance.now()` and
  `Date.now()` (`web-time`), and `ThreadCpu` counts wall-clock time.
- **Compiling:** the parser recurses once a level of syntax and has no guard of its own, so a program is parsed on a
  thread with the stack its nesting needs, by a bound read from its bytes (`nesting.rs`). A program bounded past
  `MAX_COMPILE_LEVELS` (65,536; the bound takes each token of the longest item at each depth for a level, so it is
  far above the 2,000 levels the compiler takes) is refused before it is parsed: what a hostile source costs to
  refuse doesn't grow with its depth. A regular expression literal has its flags and its syntax checked, in time by
  its length, and is compiled where the program evaluates it, within that run's limits: a compile takes time by what
  a pattern holds, and nothing limits a program's compile. So a literal that is valid syntax and that the regex
  compiler refuses (more than 65,535 loops) throws its `SyntaxError` when it is evaluated.
- Layout: `crates/psychoscript` (compiler on `oxc_parser`, VM, standard library, host functions, snapshots, and
  `thread_clock`: a thread's CPU time, read on it or from another thread, for hosts too), `crates/psychoscript-gpu`
  (GPU canvases: a program's WebGPU batches checked and replayed on a host's `wgpu` device, its `README.md`),
  `crates/psychoscript-mobile` (UniFFI bindings for iOS and Android, its `README.md`), `conformance/` (generators and
  recordings), `bench/`, `test262/`.

Rules: pure Rust and few dependencies, no `unsafe` (outside the `thread_clock` module, whose blocks are each one
documented OS call; psychoscript-mobile's FFI, JNI and surfaces are its only other `unsafe`, each with its `SAFETY`
comment), never panic on user input, and unsupported syntax throws `UnsupportedSyntax` with a location where
it runs.
