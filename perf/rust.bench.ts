// The Rust implementation's gates and split interpreter workloads, held with strobe.
//
// Two release binaries are built into `rust/target/release/` (with `--target-dir target` so `CARGO_TARGET_DIR`
// never breaks strobe or collides across `--base`/`--head`):
//   - `gates` (with a counting global allocator) runs the 3 deterministic per-PR gates, exiting 1 on failure and
//     printing `gate <name>=<n>` lines reported as exact `count.*` counters:
//       zero-alloc  hot paths (numeric, property, closure, array, typed, method, LiveSession, HostCtx local_fn)
//                   allocate 0 extra times over 999,000 extra iterations, each in its own fresh session
//       no-leak     whole lifetimes, long-lived incremental GC cycles (>64k allocs/round), and LiveSession
//                   thread-local stores give back every byte
//       durable     200 save -> bytes -> restore session hops match (numbers & strings), plus Program::suspend ->
//                   to_bytes -> from_bytes -> Runtime::resume on an in-flight idempotent async call; snapshot sizes = base's
//   - `psychoscript-bench` (NO counting global allocator) runs clean, split per-workload CPU benchmarks
//     (`noworse: "2%"`, quiet-machine / overnight timing gate alongside callgrind):
//       bench-numeric, bench-closure, bench-array, bench-json, bench-map-set, bench-tool
//
//   bunx strobe bench perf/rust.bench.ts --head . --check                                 # absolute gates + workloads, once
//   bunx strobe bench perf/rust.bench.ts --head . --check --base origin/dev --noworse count.snapshot.bytes
//   bunx strobe bench perf/rust.bench.ts --base origin/dev --head .                       # timed: CPU verdicts
import { bench, cli, type Context } from "@hona/strobe"

const isWin = process.platform === "win32"
const bin = (name: string) => (isWin ? `.\\rust\\target\\release\\${name}.exe` : `./rust/target/release/${name}`)

const gates = bin("gates")
const runner = bin("psychoscript-bench")

/** Runs one deterministic gate, fails the run if it failed, and reports its `gate <name>=<n>` lines as `count.<name>`. */
async function gate(ctx: Context<{}>, name: string) {
  const { code, output } = await ctx.exec(`${gates} ${name}`)
  if (code !== 0) throw new Error(`gate ${name} failed:\n${output}`)
  for (const [, metric, value] of output.matchAll(/^gate (\S+)=(\d+)$/gm)) ctx.count(metric, Number(value))
}

/** Runs one clean, un-instrumented `psychoscript-bench` workload. */
async function workload(ctx: Context<{}>, slug: string, iterations: number) {
  const { code, output } = await ctx.exec(`${runner} --filter ${slug} --iterations ${iterations}`)
  if (code !== 0) throw new Error(`bench ${slug} failed:\n${output}`)
}

const ZERO_ALLOC_PATHS = ["numeric", "property", "closure", "array", "typed", "method", "live", "host_ctx"]

export default bench({
  targets: {
    rust: cli(gates, {
      build:
        "cd rust && cargo build --release --locked --target-dir target -p psychoscript-bench --bin gates --bin psychoscript-bench",
    }),
  },
  cases: {
    "zero-alloc": {
      primary: "cpu.work",
      metrics: ZERO_ALLOC_PATHS.map((path) => `count.allocs.${path}`),
      noworse: { "cpu.work": "2%" },
      run: (ctx) => gate(ctx, "zero-alloc"),
    },
    "no-leak": {
      primary: "cpu.work",
      metrics: [
        "count.leak.bytes",
        "count.leak.lifetimes.bytes",
        "count.leak.gc.bytes",
        "count.leak.live_session.bytes",
      ],
      noworse: { "cpu.work": "2%" },
      run: (ctx) => gate(ctx, "no-leak"),
    },
    durable: {
      primary: "cpu.work",
      metrics: ["count.snapshot.bytes", "count.suspend.bytes"],
      noworse: { "cpu.work": "2%", "count.snapshot.bytes": "0%", "count.suspend.bytes": "0%" },
      run: (ctx) => gate(ctx, "durable"),
    },
    "bench-numeric": {
      primary: "cpu.work",
      noworse: "2%",
      run: (ctx) => workload(ctx, "numeric-loop", 8),
    },
    "bench-closure": {
      primary: "cpu.work",
      noworse: "2%",
      run: (ctx) => workload(ctx, "closure-recursion", 14),
    },
    "bench-array": {
      primary: "cpu.work",
      metrics: ["memory.peak"],
      noworse: "2%",
      run: (ctx) => workload(ctx, "array-callbacks", 2),
    },
    "bench-json": {
      primary: "cpu.work",
      metrics: ["memory.peak"],
      noworse: "2%",
      run: (ctx) => workload(ctx, "json-round-trip", 1),
    },
    "bench-map-set": {
      primary: "cpu.work",
      metrics: ["memory.peak"],
      noworse: "2%",
      run: (ctx) => workload(ctx, "map-set-ops", 2),
    },
    "bench-tool": {
      primary: "cpu.work",
      metrics: ["memory.peak"],
      noworse: "2%",
      run: (ctx) => workload(ctx, "tool-fan-out", 40),
    },
  },
})
