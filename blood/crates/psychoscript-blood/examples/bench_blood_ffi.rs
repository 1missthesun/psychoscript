//! Runs the bench programs through `psychoscript_blood::Runtime`: the nine standard programs of
//! `rust/bench/src/main.rs` plus the four typed-array ones, one warm-up run and then N timed runs,
//! reporting median and fastest wall-clock milliseconds. This is the Rust-over-C-ABI column.
//!
//! Usage: bench_blood_ffi [--iterations N] [--filter name] [--json]
//! `--iterations 0` runs only the warm-up, for one-shot measurements such as peak RSS.

use std::path::PathBuf;
use std::time::Instant;

use psychoscript_blood::serde_json::json;
use psychoscript_blood::{Json, Runtime, reference_tools_namespace};

/// Case files and reference names, in the reference order: the nine standard programs and the four
/// typed-array ones, which live in `rust/bench/typed`.
const CASES: [(&str, &str, bool); 13] = [
    ("numeric-loop", "numeric loop", false),
    ("closure-recursion", "closure recursion (fib 22)", false),
    ("array-callbacks", "array callbacks (50k)", false),
    ("promise-fan-out", "promise fan-out (5k)", false),
    ("tool-fan-out", "tool fan-out (1k)", false),
    ("json-round-trip", "JSON round-trip", false),
    ("generator-iteration", "generator iteration", false),
    ("string-building", "string building", false),
    ("map-set-ops", "Map/Set ops", false),
    ("typed-fill", "Float32Array fill (100k x10)", true),
    ("typed-matrix", "Float32Array 4x4 multiply (10k)", true),
    ("vertex-transform", "vertex transform (1k x60)", true),
    ("host-bytes", "host bytes, Float32Array (60)", true),
];

fn main() {
    let mut iterations = 11usize;
    let mut filter = String::new();
    let mut json_output = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--iterations" => {
                iterations = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("--iterations N")
            }
            "--filter" => filter = args.next().expect("--filter name"),
            "--json" => json_output = true,
            other => panic!("unknown argument {other}"),
        }
    }

    // The bench runtime, as the reference drivers make it: the `tools` namespace of
    // `rust/conformance/reference.rs`.
    let runtime = Runtime::new().namespace("tools", reference_tools_namespace());
    let mut report = Vec::new();
    for (slug, name, typed) in CASES {
        if !(slug.contains(&filter) || name.contains(&filter)) {
            continue;
        }
        let path = case_path(slug, typed);
        let code = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let value = match runtime.execute(&code).result {
            Ok(v) => v,
            Err(diagnostic) => panic!("{name} failed: {diagnostic}"),
        };
        let times: Vec<f64> = (0..iterations)
            .map(|_| {
                let start = Instant::now();
                let _ = runtime.execute(&code);
                start.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        if times.is_empty() {
            continue;
        }
        let mut sorted = times.clone();
        sorted.sort_by(f64::total_cmp);
        let (median, min) = (sorted[sorted.len() / 2], sorted[0]);
        if json_output {
            report.push(json!({
                "slug": slug,
                "name": name,
                "value": value,
                "median_ms": median,
                "min_ms": min,
                "times_ms": times,
            }));
        } else {
            println!("{name:<28} {median:>8.1} ms  (min {min:.1} ms)");
        }
    }
    if json_output {
        println!("{}", Json::from(report));
    }
}

/// Where a case's program is: `rust/conformance/cases` for the standard ones, `rust/bench/typed` for
/// the typed-array ones.
fn case_path(slug: &str, typed: bool) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../rust");
    let dir = if typed {
        root.join("bench/typed")
    } else {
        root.join("conformance/cases")
    };
    dir.join(format!("bench-{slug}.js"))
}
