# Rust `psychoscript` vs Blood `psychoscript` (`--cdylib`) Benchmark Comparison
Measured on `m5.lan (Darwin arm64)`.
- **Methodology**: 1 untimed warmup checking result value + **11 timed iterations median** (matching `rust/bench/compare.sh`); cold start = **20 runs median** after 1 warmup (`return 1`); Peak RSS via `/usr/bin/time -l` on 1 warmup run (`--iterations 0`).
- **Three columns**:
  1. **Rust `psychoscript`** (`rust/target/release/psychoscript-bench`)
  2. **Blood Native** (`blood/bin/psychoscript-blood` — pure Blood, zero C-ABI crossing)
  3. **Blood C11 `.dylib` (Rust FFI)** (`blood/crates/psychoscript-blood/target/release/examples/bench_blood_ffi` dynamically linked to `libpsychoscript_blood.dylib`)

## 1. Runtime Benchmarks (Median of 11 Iterations, ms)

| Benchmark | Rust (ms) | Blood Native (ms) | Blood C-ABI (ms) | Blood Native / Rust | Blood C-ABI / Rust | C-ABI / Native |
|---|---:|---:|---:|---:|---:|---:|
| `numeric-loop` | 4.21 | 3.60 | 3.90 | 0.85x | 0.93x | 1.08x |
| `closure-recursion` | 1.31 | 1.17 | 1.26 | 0.89x | 0.96x | 1.08x |
| `array-callbacks` | 8.77 | 5.74 | 5.81 | 0.66x | 0.66x | 1.01x |
| `promise-fan-out` | 0.94 | 0.77 | 0.76 | 0.82x | 0.81x | 0.99x |
| `tool-fan-out` | 0.41 | 0.21 | 0.28 | 0.51x | 0.69x | 1.35x |
| `json-round-trip` | 8.26 | 7.20 | 7.22 | 0.87x | 0.87x | 1.00x |
| `generator-iteration` | 1.12 | 0.94 | 0.98 | 0.83x | 0.87x | 1.04x |
| `string-building` | 2.97 | 2.44 | 2.50 | 0.82x | 0.84x | 1.02x |
| `map-set-ops` | 4.45 | 3.31 | 3.31 | 0.74x | 0.74x | 1.00x |
| `typed-fill` | 19.38 | 16.77 | 16.87 | 0.86x | 0.87x | 1.01x |
| `typed-matrix` | 21.87 | 16.60 | 15.12 | 0.76x | 0.69x | 0.91x |
| `vertex-transform` | 9.76 | 7.03 | 7.20 | 0.72x | 0.74x | 1.02x |
| `host-bytes` | 1.03 | 0.66 | 0.78 | 0.64x | 0.76x | 1.19x |

### Result Value Verification

| Benchmark | Rust Value | Blood Native Value | Blood C-ABI Value | Exact Parity |
|---|---|---|---|---|
| `numeric-loop` | `145003` | `145003` | `145003` | YES |
| `closure-recursion` | `17711` | `17711` | `17711` | YES |
| `array-callbacks` | `[1666633334, 2, 99992]` | `[1666633334, 2, 99992]` | `[1666633334, 2, 99992]` | YES |
| `promise-fan-out` | `5000` | `5000` | `5000` | YES |
| `tool-fan-out` | `1000` | `1000` | `1000` | YES |
| `json-round-trip` | `726380` | `726380` | `726380` | YES |
| `generator-iteration` | `1249975000` | `1249975000` | `1249975000` | YES |
| `string-building` | `258889` | `258889` | `258889` | YES |
| `map-set-ops` | `161996000` | `161996000` | `161996000` | YES |
| `typed-fill` | `25004250000` | `25004250000` | `25004250000` | YES |
| `typed-matrix` | `-2500` | `-2500` | `-2500` | YES |
| `vertex-transform` | `81.15693980455399` | `81.15693980455399` | `81.15693980455399` | YES |
| `host-bytes` | `989211` | `989211` | `989211` | YES |

## 2. Cold Start (`return 1`, Median of 20 Runs)

| Runtime | Median (ms) | Min (ms) | Max (ms) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|
| Rust `embed` | 2.43 | 2.18 | 3.12 | 4.33 |
| Blood Native CLI | 2.19 | 2.01 | 2.52 | 3.62 |
| Rust + Blood C11 `.dylib` (`embed_blood`) | 2.37 | 2.15 | 2.61 | 3.81 |

## 3. Peak RSS per Benchmark Case (MiB, `/usr/bin/time -l`)

| Benchmark | Rust (MiB) | Blood Native (MiB) | Blood C-ABI (MiB) |
|---|---:|---:|---:|
| `numeric-loop` | 4.72 | 3.83 | 4.11 |
| `closure-recursion` | 4.78 | 3.92 | 4.14 |
| `array-callbacks` | 7.73 | 5.70 | 5.98 |
| `promise-fan-out` | 8.45 | 7.88 | 8.06 |
| `tool-fan-out` | 7.03 | 5.00 | 5.31 |
| `json-round-trip` | 15.03 | 19.72 | 19.98 |
| `generator-iteration` | 4.81 | 4.03 | 4.27 |
| `string-building` | 7.92 | 8.53 | 8.78 |
| `map-set-ops` | 8.00 | 5.91 | 6.19 |
| `typed-fill` | 5.45 | 4.48 | 4.75 |
| `typed-matrix` | 5.12 | 4.08 | 4.38 |
| `vertex-transform` | 5.22 | 4.16 | 4.38 |
| `host-bytes` | 5.42 | 4.23 | 4.53 |

## 4. Artifact Sizes & Build Store Footprint

| Artifact | Unstripped | Stripped |
|---|---:|---:|
| `blood/bin/libpsychoscript_blood.dylib` (`--cdylib`) | 4.70 MiB (4,923,632 B) | 3.34 MiB (3,506,992 B) |
| `blood/bin/psychoscript-blood` (native Blood CLI) | 3.67 MiB (3,847,680 B) | 3.67 MiB (3,847,696 B) |
| `blood/crates/psychoscript-blood/target/release/examples/embed_blood` (Rust FFI host binary) | 0.59 MiB (614,624 B) | 0.47 MiB (493,640 B) |
| `rust/target/release/examples/embed` (Rust `psychoscript`) | 12.61 MiB (13,220,208 B) | 11.67 MiB (12,239,464 B) |
| `rust/target/release/psychoscript-bench` (Rust bench binary) | 12.73 MiB (13,348,736 B) | 11.77 MiB (12,339,368 B) |
| `libpsychoscript.rlib` (Rust release rlib) | 25.49 MiB (26,729,320 B) | n/a |
| Blood `.blood/` store footprint | 484M | — |
| Rust `target/` footprint (debug + release) | 464M | — |
