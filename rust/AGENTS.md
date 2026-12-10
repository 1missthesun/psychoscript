# psychoscript (Rust)

Rules and verification gates for `rust/`. Complements the repository root `AGENTS.md` (TypeScript reference workflow and required Pre-PR verification matrix) and `rust/README.md` (API and design overview).

## Scope & Boundaries

- **Generic crates stay generic:** `psychoscript`, `psychoscript-mobile`, and `psychoscript-gpu` are generic language/embedding crates — zero widget-specific or app-specific code (host/widget glue belongs in consumers like `opencode`).
- **Unsafe code:** `#![deny(unsafe_code)]` across `psychoscript`; only `src/thread_clock.rs` is exempt (one documented OS thread-CPU syscall per block). `psychoscript-mobile` allows `SAFETY`-commented FFI/JNI/surface blocks only.
- **Toolchain & features:** Rust toolchain is pinned by `rust/rust-toolchain.toml` (`1.99.1`). Avoid new dependencies without strong justification. `psychoscript` enables `locale` by default and must always build and lint with default features, `--no-default-features`, `--features labels`, and `wasm32-unknown-unknown`.
- **No TypeScript mode:** never add TypeScript syntax stripping to PsychoScript (`oxc` type stripping belongs in hosts).
- **Untrusted input:** never panic on user input; unsupported syntax throws `UnsupportedSyntax` with a source location.

## Engineering Discipline

- **Minimal, targeted diffs:** smallest change that solves the task — no drive-by refactors, cleanups, or scope creep.
- **No workarounds:** fix root causes cleanly.
- **Correctness first, then performance.**
- **Fixes in their own PR:** any agent-observable language behavior fix goes in **both** `src/` (TS) and `rust/` in one dedicated PR. Code Mode (`src/`) must never degrade — any TS change Code Mode could observe must be opt-in.
- **TS/Rust alignment:** port only observable language behavior (ECMA-262 semantics, error messages/stacks, limits), never TS internals or platform quirks. Rust keeps its own typed-array design (always on, shared `Storage`, zero-copy lend to sync hosts) and Rust-only embedder APIs (`Session`, `LiveSession`, `CompiledModule`, `HostFunction::direct`/`HostCtx`, `Limits::{max_heap_bytes, max_source_bytes, clock, slice_ms}`, `Runtime::{locale, offload, measure_heap}`, the `labels` feature's `Runtime::labels` and `HostValue::Labeled`).
- **PR hygiene:** squash-merge into `dev`; keep PR descriptions short and include the empirical Pre-PR verification matrix from root `AGENTS.md`. Any `.github/` change requires `@thdxr`.

## Durability & Portability

- **Pause/resume anywhere:** any run or `Session` can pause/save at any point, serialize via `to_bytes`/`from_bytes`, move to another machine/architecture, and resume cleanly in the same build (`build_id()`, `snapshot::FORMAT` = 4, `LABELED_FORMAT` = 7 for a state that holds labels; bump `FORMAT` when snapshot wire shape changes).
- **No GC state in snapshots:** resume starts a fresh GC cycle; never block pause waiting for GC to finish.
- **Locale-provider independent:** `Runtime::locale` is host configuration — never hash it into `build_id()` or save it in snapshots.
- **Limits & budgets carry across resume:** preserve `activeUs`/`activeMs`, `stretchUs`/`stretchTotalUs`, `totalUs`, and `waitedUs`, and record initialized lazy built-ins regardless of metering so save-without / resume-with matches.
- **No escaping heap handles:** `Val<'a>` cannot escape a `HostCtx` call. `LiveSession` is explicitly `!Send` and non-durable when using pinned roots or thread-local host state.
- **Iterative deep drops:** host-provided deep `HostValue`/`Data` drops inside the runtime must be iterative (`HostValue::discard` / `Data::discard`), never overflowing the native stack.

## Layout & Performance Invariants

- **`vm::layout` (enforced by tests):**
  - `offset_of!(Vm, stack) + size_of::<Vec<Slot>>() <= 512` (`offset_of!(Vm, stack) <= 488` for arm64 paired load/store; box cold/rare `Vm` state at the tail).
  - `size_of::<object::Kind>() == 32` (box payloads > 24 B).
  - Keep `Option<CallSite>` niche-packed (8 B).
- **Hot-path instruction bar (deterministic, any machine):** within **±0.1%** callgrind instruction count (`Ir`) vs `origin/dev` across all 9 standard bench programs (`numeric-loop`, `closure-recursion`, `array-callbacks`, `promise-fan-out`, `tool-fan-out`, `json-round-trip`, `generator-iteration`, `string-building`, `map-set-ops`), using release builds, equal-length binary paths, and `env -i` (run `bash scripts/callgrind-gate.sh` from `rust/`).
- **GC pause & allocation discipline:** GC steps must stay bounded (no unbounded fixpoint, sweep, or trim steps); keep `trace::<false>` zero-cost when no weak tables exist; hot loops must allocate 0 Rust heap allocs per iteration; 0 leaked bytes across lifetimes and GC cycles.

## Required Gates

Run from `rust/` unless noted.

### 1. Static & cross-target

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked -p psychoscript --no-default-features --all-targets -- -D warnings
cargo clippy --locked -p psychoscript --features labels --all-targets -- -D warnings
cargo clippy --locked --target wasm32-unknown-unknown -p psychoscript --all-targets -- -D warnings
```

### 2. Tests, durability & parity

```sh
# CI workspace split (GPU device tests run locally, not in CI)
cargo test --locked --workspace --no-fail-fast --exclude psychoscript-gpu --exclude psychoscript-mobile
cargo test --locked --no-fail-fast -p psychoscript-gpu --lib
cargo test --locked --no-fail-fast -p psychoscript-mobile --no-default-features --features locale
cargo test --locked -p psychoscript --no-default-features --test locale_fallback
# Value labels (LABELS.md), compiled only with the feature; also with PSYCHOSCRIPT_ROUNDTRIP=1 and PSYCHOSCRIPT_GC_STRESS=1
cargo test --locked -p psychoscript --features labels --test labels

# GC stress & durability round-trip
PSYCHOSCRIPT_GC_STRESS=1 cargo test --locked -p psychoscript
PSYCHOSCRIPT_ROUNDTRIP=1 cargo test --locked -p psychoscript-bench --test conformance
# Also run when touching snapshot, session, modules, or clock:
PSYCHOSCRIPT_ROUNDTRIP=1 cargo test --locked -p psychoscript --test snapshot --test session --test modules --test clock

# Recording drift (must leave 0 diff)
bun conformance/generate.ts && bun conformance/host.ts && bun conformance/boundary.ts && bun conformance/streaming.ts
git diff --exit-code -- conformance

# Compiler / VM / stdlib changes: test262 (19,981/19,984; 3 known skips in test262/rust-skipped.txt — never add entries)
bash test262/run.sh
```

### 3. Callgrind & Strobe gates

```sh
# Deterministic callgrind instruction gate (Linux, from rust/, <= +0.1% Ir vs origin/dev):
bash scripts/callgrind-gate.sh
```

From repository root (`perf/rust.bench.ts`):

```sh
# Deterministic per-PR gates (safe on any machine): zero-alloc, no-leak, durable
./node_modules/.bin/strobe bench perf/rust.bench.ts --head . --check
# Hold snapshot size against dev (count.snapshot.bytes):
./node_modules/.bin/strobe bench perf/rust.bench.ts --head . --check --base origin/dev --noworse count.snapshot.bytes

# Quiet-machine / overnight wall-clock CPU gates (bench-* cases driving psychoscript-bench without the Counting
# allocator, noworse: 2% on cpu.work) — complements callgrind ±0.1% by catching cache misses, branch mispredictions,
# and atomic contention:
./node_modules/.bin/strobe bench perf/rust.bench.ts --base origin/dev --head .
```

### 4. Crates.io release sanity

- Run `cargo semver-checks` and `cargo publish --dry-run`.
- Publish only from Linux or macOS — never Windows without `core.symlinks = true`, because crate `LICENSE` files are symlinks to `../../../LICENSE`.
