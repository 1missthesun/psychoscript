#!/usr/bin/env python3
"""Head-to-head 3-column benchmark: Rust psychoscript vs Blood native CLI vs Blood C11 shared lib (Rust FFI)."""

import argparse
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
BLOOD_DIR = ROOT / "blood"
RUST_DIR = ROOT / "rust"
FFI_CRATE_DIR = BLOOD_DIR / "crates" / "psychoscript-blood"
OUT_MD = BLOOD_DIR / "benchmarks" / "COMPARISON.md"

LIB_EXT = "dylib" if sys.platform == "darwin" else "so"
RUST_BENCH_BIN = RUST_DIR / "target" / "release" / "psychoscript-bench"
RUST_EMBED_BIN = RUST_DIR / "target" / "release" / "examples" / "embed"
BLOOD_CLI_BIN = BLOOD_DIR / "bin" / "psychoscript-blood"
BLOOD_DYLIB = BLOOD_DIR / "bin" / f"libpsychoscript_blood.{LIB_EXT}"
FFI_BENCH_BIN = FFI_CRATE_DIR / "target" / "release" / "examples" / "bench_blood_ffi"
FFI_EMBED_BIN = FFI_CRATE_DIR / "target" / "release" / "examples" / "embed_blood"

STD_CASES = [
    ("numeric-loop", RUST_DIR / "conformance" / "cases" / "bench-numeric-loop.js"),
    ("closure-recursion", RUST_DIR / "conformance" / "cases" / "bench-closure-recursion.js"),
    ("array-callbacks", RUST_DIR / "conformance" / "cases" / "bench-array-callbacks.js"),
    ("promise-fan-out", RUST_DIR / "conformance" / "cases" / "bench-promise-fan-out.js"),
    ("tool-fan-out", RUST_DIR / "conformance" / "cases" / "bench-tool-fan-out.js"),
    ("json-round-trip", RUST_DIR / "conformance" / "cases" / "bench-json-round-trip.js"),
    ("generator-iteration", RUST_DIR / "conformance" / "cases" / "bench-generator-iteration.js"),
    ("string-building", RUST_DIR / "conformance" / "cases" / "bench-string-building.js"),
    ("map-set-ops", RUST_DIR / "conformance" / "cases" / "bench-map-set-ops.js"),
]

TYPED_CASES = [
    ("typed-fill", RUST_DIR / "bench" / "typed" / "bench-typed-fill.js"),
    ("typed-matrix", RUST_DIR / "bench" / "typed" / "bench-typed-matrix.js"),
    ("vertex-transform", RUST_DIR / "bench" / "typed" / "bench-vertex-transform.js"),
    ("host-bytes", RUST_DIR / "bench" / "typed" / "bench-host-bytes.js"),
]

ALL_CASES = STD_CASES + TYPED_CASES


def run_cmd(cmd, cwd=None, timeout=120):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)


def measure_rss_mib(cmd, cwd=None, timeout=60):
    if sys.platform == "darwin":
        r = run_cmd(["/usr/bin/time", "-l"] + cmd, cwd=cwd, timeout=timeout)
        m = re.search(r"(\d+)\s+maximum resident set size", r.stderr)
        if not m:
            return None
        return int(m.group(1)) / (1024.0 * 1024.0)
    r = run_cmd(["/usr/bin/time", "-v"] + cmd, cwd=cwd, timeout=timeout)
    m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", r.stderr)
    if not m:
        return None
    return int(m.group(1)) / 1024.0


def measure_cold_start(cmd, runs=20, cwd=None):
    # 1 untimed warmup
    w = run_cmd(cmd, cwd=cwd, timeout=30)
    if w.returncode != 0:
        raise RuntimeError(f"cold start warmup failed for {cmd}: {w.stderr}")
    samples = []
    for _ in range(runs):
        t0 = time.perf_counter()
        r = run_cmd(cmd, cwd=cwd, timeout=30)
        t1 = time.perf_counter()
        if r.returncode != 0:
            raise RuntimeError(f"cold start failed for {cmd}: {r.stderr}")
        samples.append((t1 - t0) * 1000.0)
    samples.sort()
    return samples[len(samples) // 2], samples[0], samples[-1]


def file_sizes(path, is_dylib=False):
    raw = path.stat().st_size
    with tempfile.NamedTemporaryFile(delete=False) as tmp:
        tmp_path = tmp.name
    try:
        shutil.copy2(path, tmp_path)
        if sys.platform == "darwin":
            strip_args = ["strip", "-x", tmp_path] if is_dylib else ["strip", tmp_path]
        else:
            strip_args = ["strip", "--strip-unneeded", tmp_path] if is_dylib else ["strip", tmp_path]
        run_cmd(strip_args)
        stripped = pathlib.Path(tmp_path).stat().st_size
    finally:
        try:
            os.unlink(tmp_path)
        except OSError:
            pass
    return raw, stripped


def du_size(path):
    r = run_cmd(["du", "-sh", str(path)])
    return r.stdout.strip().split()[0] if r.returncode == 0 and r.stdout.strip() else "n/a"


def bench_rust(slug, iters=11):
    r = run_cmd([str(RUST_BENCH_BIN), "--iterations", str(iters), "--filter", slug, "--json"], cwd=RUST_DIR)
    if r.returncode != 0:
        return {"ok": False, "err": r.stderr.strip()[:100]}
    arr = json.loads(r.stdout)
    for row in arr:
        if row.get("slug") == slug:
            return {"ok": True, "median_ms": row["median_ms"], "min_ms": row["min_ms"], "value": row.get("value")}
    return {"ok": False, "err": "slug not found"}


def bench_blood_native(js_path, iters=11):
    r = run_cmd([str(BLOOD_CLI_BIN), "--bench", str(js_path), str(iters)], cwd=BLOOD_DIR)
    if r.returncode != 0:
        return {"ok": False, "err": (r.stdout + r.stderr).strip()[:120]}
    row = json.loads(r.stdout.strip().splitlines()[-1])
    if not row.get("ok"):
        return {"ok": False, "err": str(row)[:120]}
    return {"ok": True, "median_ms": float(row["median_ms"]), "min_ms": float(row["min_ms"]), "value": row.get("value")}


def bench_blood_ffi(slug, iters=11):
    r = run_cmd([str(FFI_BENCH_BIN), "--iterations", str(iters), "--filter", slug, "--json"], cwd=FFI_CRATE_DIR)
    if r.returncode != 0:
        return {"ok": False, "err": (r.stdout + r.stderr).strip()[:120]}
    arr = json.loads(r.stdout)
    for row in arr:
        if row.get("slug") == slug:
            return {"ok": True, "median_ms": float(row["median_ms"]), "min_ms": float(row["min_ms"]), "value": row.get("value")}
    return {"ok": False, "err": "slug not found"}


def fmt_ms(d):
    return f"{d['median_ms']:.2f}" if d.get("ok") else "ERR"


def fmt_ratio(num, den):
    if num.get("ok") and den.get("ok") and den["median_ms"] > 0:
        return f"{num['median_ms'] / den['median_ms']:.2f}x"
    return "n/a"


def fmt_mib(v):
    return f"{v:.2f}" if v is not None else "n/a"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--iterations", type=int, default=11, help="Timed iterations per benchmark (default: 11)")
    parser.add_argument("--out", type=pathlib.Path, default=OUT_MD, help="Output markdown path")
    parser.add_argument("--no-write", action="store_true", help="Print report to stdout without writing a file")
    args = parser.parse_args()

    missing = [p for p in (RUST_BENCH_BIN, RUST_EMBED_BIN, BLOOD_CLI_BIN, BLOOD_DYLIB, FFI_BENCH_BIN, FFI_EMBED_BIN) if not p.exists()]
    if missing:
        print("Missing required binaries:", file=sys.stderr)
        for p in missing:
            print(f"  - {p}", file=sys.stderr)
        sys.exit(1)

    print("Running 3-column Rust vs Blood Native vs Blood C11 shared-lib benchmarks...")
    results = []
    rss_rows = []
    for slug, path in ALL_CASES:
        print(f"  [{slug}] ...", flush=True)
        r_rust = bench_rust(slug, args.iterations)
        r_nat = bench_blood_native(path, args.iterations)
        r_ffi = bench_blood_ffi(slug, args.iterations)
        results.append((slug, r_rust, r_nat, r_ffi))

        rss_rust = measure_rss_mib([str(RUST_BENCH_BIN), "--iterations", "0", "--filter", slug], cwd=RUST_DIR)
        rss_nat = measure_rss_mib([str(BLOOD_CLI_BIN), "--bench", str(path), "0"], cwd=BLOOD_DIR)
        rss_ffi = measure_rss_mib([str(FFI_BENCH_BIN), "--iterations", "0", "--filter", slug], cwd=FFI_CRATE_DIR)
        rss_rows.append((slug, rss_rust, rss_nat, rss_ffi))

    print("Running cold-start benchmarks (20 runs each)...", flush=True)
    cold_rust = measure_cold_start([str(RUST_EMBED_BIN)], 20, cwd=RUST_DIR)
    cold_nat = measure_cold_start([str(BLOOD_CLI_BIN), "--eval", "return 1"], 20, cwd=BLOOD_DIR)
    cold_ffi = measure_cold_start([str(FFI_EMBED_BIN)], 20, cwd=FFI_CRATE_DIR)
    rss_cold_rust = measure_rss_mib([str(RUST_EMBED_BIN)], cwd=RUST_DIR)
    rss_cold_nat = measure_rss_mib([str(BLOOD_CLI_BIN), "--eval", "return 1"], cwd=BLOOD_DIR)
    rss_cold_ffi = measure_rss_mib([str(FFI_EMBED_BIN)], cwd=FFI_CRATE_DIR)

    print("Measuring artifact sizes & store footprints...", flush=True)
    sz_dylib = file_sizes(BLOOD_DYLIB, is_dylib=True)
    sz_bcli = file_sizes(BLOOD_CLI_BIN, is_dylib=False)
    sz_rbench = file_sizes(RUST_BENCH_BIN, is_dylib=False)
    sz_rembed = file_sizes(RUST_EMBED_BIN, is_dylib=False)
    sz_fembed = file_sizes(FFI_EMBED_BIN, is_dylib=False)
    rlib_matches = sorted((RUST_DIR / "target" / "release" / "deps").glob("libpsychoscript-*.rlib"))
    sz_rlib = rlib_matches[0].stat().st_size if rlib_matches else 0
    blood_store = du_size(BLOOD_DIR / ".blood")
    rust_target = du_size(RUST_DIR / "target")

    rss_cmd = "/usr/bin/time -l" if sys.platform == "darwin" else "/usr/bin/time -v"
    host_desc = f"{platform.node()} ({platform.system()} {platform.machine()})"

    lines = []
    lines.append("# Rust `psychoscript` vs Blood `psychoscript` (`--cdylib`) Benchmark Comparison\n")
    lines.append(f"Measured on `{host_desc}`.\n")
    lines.append(f"- **Methodology**: 1 untimed warmup checking result value + **{args.iterations} timed iterations median** (matching `rust/bench/compare.sh`); cold start = **20 runs median** after 1 warmup (`return 1`); Peak RSS via `{rss_cmd}` on 1 warmup run (`--iterations 0`).\n")
    lines.append("- **Three columns**:\n")
    lines.append("  1. **Rust `psychoscript`** (`rust/target/release/psychoscript-bench`)\n")
    lines.append("  2. **Blood Native** (`blood/bin/psychoscript-blood` — pure Blood, zero C-ABI crossing)\n")
    lines.append(f"  3. **Blood C11 `.{LIB_EXT}` (Rust FFI)** (`blood/crates/psychoscript-blood/target/release/examples/bench_blood_ffi` dynamically linked to `libpsychoscript_blood.{LIB_EXT}`)\n\n")

    lines.append(f"## 1. Runtime Benchmarks (Median of {args.iterations} Iterations, ms)\n\n")
    lines.append("| Benchmark | Rust (ms) | Blood Native (ms) | Blood C-ABI (ms) | Blood Native / Rust | Blood C-ABI / Rust | C-ABI / Native |\n")
    lines.append("|---|---:|---:|---:|---:|---:|---:|\n")
    for slug, rr, rn, rf in results:
        lines.append(
            f"| `{slug}` | {fmt_ms(rr)} | {fmt_ms(rn)} | {fmt_ms(rf)} | "
            f"{fmt_ratio(rn, rr)} | {fmt_ratio(rf, rr)} | {fmt_ratio(rf, rn)} |\n"
        )

    lines.append("\n### Result Value Verification\n\n")
    lines.append("| Benchmark | Rust Value | Blood Native Value | Blood C-ABI Value | Exact Parity |\n")
    lines.append("|---|---|---|---|---|\n")
    for slug, rr, rn, rf in results:
        vr = json.dumps(rr.get("value")) if rr.get("ok") else f"ERR: {rr.get('err')}"
        vn = json.dumps(rn.get("value")) if rn.get("ok") else f"ERR: {rn.get('err')}"
        vf = json.dumps(rf.get("value")) if rf.get("ok") else f"ERR: {rf.get('err')}"
        same = False
        if rr.get("ok") and rn.get("ok") and rf.get("ok"):
            if rr["value"] == rn["value"] == rf["value"]:
                same = True
            elif all(isinstance(x, (int, float)) for x in (rr["value"], rn["value"], rf["value"])):
                same = abs(float(rr["value"]) - float(rn["value"])) < 1e-6 and abs(float(rr["value"]) - float(rf["value"])) < 1e-6
        lines.append(f"| `{slug}` | `{vr}` | `{vn}` | `{vf}` | {'YES' if same else 'DIFF'} |\n")

    lines.append("\n## 2. Cold Start (`return 1`, Median of 20 Runs)\n\n")
    lines.append("| Runtime | Median (ms) | Min (ms) | Max (ms) | Peak RSS (MiB) |\n")
    lines.append("|---|---:|---:|---:|---:|\n")
    lines.append(f"| Rust `embed` | {cold_rust[0]:.2f} | {cold_rust[1]:.2f} | {cold_rust[2]:.2f} | {fmt_mib(rss_cold_rust)} |\n")
    lines.append(f"| Blood Native CLI | {cold_nat[0]:.2f} | {cold_nat[1]:.2f} | {cold_nat[2]:.2f} | {fmt_mib(rss_cold_nat)} |\n")
    lines.append(f"| Rust + Blood C11 `.{LIB_EXT}` (`embed_blood`) | {cold_ffi[0]:.2f} | {cold_ffi[1]:.2f} | {cold_ffi[2]:.2f} | {fmt_mib(rss_cold_ffi)} |\n")

    lines.append(f"\n## 3. Peak RSS per Benchmark Case (MiB, `{rss_cmd}`)\n\n")
    lines.append("| Benchmark | Rust (MiB) | Blood Native (MiB) | Blood C-ABI (MiB) |\n")
    lines.append("|---|---:|---:|---:|\n")
    for slug, mr, mn, mf in rss_rows:
        lines.append(f"| `{slug}` | {fmt_mib(mr)} | {fmt_mib(mn)} | {fmt_mib(mf)} |\n")

    lines.append("\n## 4. Artifact Sizes & Build Store Footprint\n\n")
    lines.append("| Artifact | Unstripped | Stripped |\n")
    lines.append("|---|---:|---:|\n")
    lines.append(f"| `blood/bin/libpsychoscript_blood.{LIB_EXT}` (`--cdylib`) | {sz_dylib[0]/1048576:.2f} MiB ({sz_dylib[0]:,} B) | {sz_dylib[1]/1048576:.2f} MiB ({sz_dylib[1]:,} B) |\n")
    lines.append(f"| `blood/bin/psychoscript-blood` (native Blood CLI) | {sz_bcli[0]/1048576:.2f} MiB ({sz_bcli[0]:,} B) | {sz_bcli[1]/1048576:.2f} MiB ({sz_bcli[1]:,} B) |\n")
    lines.append(f"| `blood/crates/psychoscript-blood/target/release/examples/embed_blood` (Rust FFI host binary) | {sz_fembed[0]/1048576:.2f} MiB ({sz_fembed[0]:,} B) | {sz_fembed[1]/1048576:.2f} MiB ({sz_fembed[1]:,} B) |\n")
    lines.append(f"| `rust/target/release/examples/embed` (Rust `psychoscript`) | {sz_rembed[0]/1048576:.2f} MiB ({sz_rembed[0]:,} B) | {sz_rembed[1]/1048576:.2f} MiB ({sz_rembed[1]:,} B) |\n")
    lines.append(f"| `rust/target/release/psychoscript-bench` (Rust bench binary) | {sz_rbench[0]/1048576:.2f} MiB ({sz_rbench[0]:,} B) | {sz_rbench[1]/1048576:.2f} MiB ({sz_rbench[1]:,} B) |\n")
    lines.append(f"| `libpsychoscript.rlib` (Rust release rlib) | {sz_rlib/1048576:.2f} MiB ({sz_rlib:,} B) | n/a |\n")
    lines.append(f"| Blood `.blood/` store footprint | {blood_store} | — |\n")
    lines.append(f"| Rust `target/` footprint (debug + release) | {rust_target} | — |\n")

    report = "".join(lines)
    if not args.no_write:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(report)
        print(f"\nWrote {args.out}\n")
    print(report)


if __name__ == "__main__":
    main()