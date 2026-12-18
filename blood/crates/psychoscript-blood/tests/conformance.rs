//! Runs every `conformance/cases/<name>.js` through `psychoscript_blood::Runtime` and compares it
//! with the reference outcome in `<name>.json`, exactly as `rust/bench/tests/conformance.rs` does
//! through the native `psychoscript` crate.
//!
//! Every case runs in a runtime with the `tools` namespace of `rust/conformance/reference.rs`, the
//! case's `bindings`, `limits` and `translate`, and only the `tools` global; a case with a
//! `// @platform "<os>"` header is checked only on that OS.
//!
//! `CONFORMANCE_FILTER=<substring>` narrows the run; `CONFORMANCE_DEFAULT_TIMEOUT_MS=<ms>` gives a
//! case that records no `limits.timeout_ms` one, and is off unless set. `CONFORMANCE_REPORT=1` prints
//! the `CONFORMANCE SCORECARD` line, a breakdown of the failures by case family, and every failure
//! before failing.

use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use psychoscript_blood::serde_json::{self, Value as Json};
use psychoscript_blood::{
    Limits, Runtime, Translate, TranslateFunctions, TranslatePromises, reference_tools_namespace,
};

/// The reference generator's runtime: only the `tools` namespace, with the case's limits and
/// translation.
fn runtime(limits: Limits, translate: Translate) -> Runtime {
    Runtime::new()
        .limits(limits)
        .translate(translate)
        .namespace("tools", reference_tools_namespace())
}

/// Runs one case and lists everything that differs from its recording.
fn check(
    name: &str,
    code: &str,
    expected: &Json,
    default_timeout_ms: Option<u64>,
) -> Result<(), String> {
    let bindings = expected["bindings"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    // A case that records no timeout keeps the runtime's own, unless the run sets a default.
    let limits = Limits {
        timeout_ms: expected["limits"]["timeout_ms"]
            .as_u64()
            .or(default_timeout_ms),
        max_output_bytes: expected["limits"]["max_output_bytes"]
            .as_u64()
            .map(|n| n as usize),
        ..Limits::default()
    };
    let translate = Translate {
        functions: match expected["translate"]["functions"].as_str() {
            Some("drop") => TranslateFunctions::Drop,
            Some("mark") => TranslateFunctions::Mark,
            Some("source") => TranslateFunctions::Source,
            _ => TranslateFunctions::Error,
        },
        promises: match expected["translate"]["promises"].as_str() {
            Some("await") => TranslatePromises::Await,
            _ => TranslatePromises::Error,
        },
    };
    let runtime = runtime(limits, translate);
    let runtime = if bindings.is_empty() {
        runtime
    } else {
        runtime.bindings(Json::Object(bindings))
    };
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| runtime.execute(code)))
        .map_err(|payload| format!("{name}: panicked: {}", panic_message(payload)))?;

    let mut problems = Vec::new();
    match (&outcome.result, expected["ok"].as_bool()) {
        (Ok(value), Some(true)) => {
            if !same(value, &expected["value"]) {
                problems.push(format!(
                    "value\n    expected: {}\n    actual:   {value}",
                    expected["value"]
                ));
            }
        }
        (Err(diagnostic), Some(false)) => {
            let kind = expected["kind"].as_str().unwrap_or_default();
            if diagnostic.kind != kind {
                problems.push(format!(
                    "kind: expected {kind}, got {} ({})",
                    diagnostic.kind, diagnostic.message
                ));
            }
        }
        (Ok(value), _) => problems.push(format!(
            "expected {} error, got ok: {value}",
            expected["kind"]
        )),
        (Err(diagnostic), _) => problems.push(format!(
            "expected ok {}, got {}: {}",
            expected["value"], diagnostic.kind, diagnostic.message
        )),
    }
    if let Some(metadata) = expected.get("metadata")
        && !same(&outcome.metadata, metadata)
    {
        problems.push(format!(
            "metadata\n    expected: {metadata}\n    actual:   {}",
            outcome.metadata
        ));
    }
    if let Some(logs) = expected.get("logs") {
        let actual = Json::from(outcome.logs.clone());
        if !same(&actual, logs) {
            problems.push(format!(
                "logs\n    expected: {logs}\n    actual:   {actual}"
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{name}: {}", problems.join("\n  ")))
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

#[test]
fn conformance() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../rust/conformance/cases");
    let filter = std::env::var("CONFORMANCE_FILTER").unwrap_or_default();
    let default_timeout_ms = std::env::var("CONFORMANCE_DEFAULT_TIMEOUT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok());
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("conformance/cases")
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .into_string()
                .ok()?
                .strip_suffix(".js")
                .map(str::to_owned)
        })
        .filter(|name| name.contains(&filter))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no conformance cases matched {filter:?}");

    let hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    let mut passed = 0usize;
    let mut skipped = 0usize;
    let mut failures: Vec<(String, String)> = Vec::new();
    for name in &names {
        let code = std::fs::read_to_string(dir.join(format!("{name}.js"))).unwrap();
        let platform = code
            .lines()
            .find_map(|line| line.strip_prefix("// @platform "))
            .map(|platform| serde_json::from_str::<String>(platform).unwrap());
        if platform.is_some_and(|platform| platform != std::env::consts::OS) {
            skipped += 1;
            continue;
        }
        let expected: Json = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap(),
        )
        .unwrap();
        match check(name, &code, &expected, default_timeout_ms) {
            Ok(()) => passed += 1,
            Err(problem) => failures.push((name.clone(), problem)),
        }
    }
    panic::set_hook(hook);

    let total = passed + failures.len() + skipped;
    if std::env::var("CONFORMANCE_REPORT").as_deref() == Ok("1") {
        println!(
            "CONFORMANCE SCORECARD: {passed} / {total} passed ({} failed, {skipped} platform-skipped)",
            failures.len()
        );
        if !failures.is_empty() {
            // The four recording families, then everything else; the order is fixed so a report is
            // comparable between runs.
            let mut families: [(&str, usize); 5] = [
                ("lang-*", 0),
                ("std-*", 0),
                ("boundary-*", 0),
                ("bench-*", 0),
                ("other", 0),
            ];
            for (name, _) in &failures {
                let family = family(name);
                if let Some((_, count)) = families.iter_mut().find(|(key, _)| *key == family) {
                    *count += 1;
                }
            }
            println!("  failures by family:");
            for (family, count) in families {
                if count > 0 {
                    println!("    {family}: {count} failed");
                }
            }
            println!();
            for (_, failure) in &failures {
                println!("{failure}\n");
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} conformance cases failed:\n{}",
        failures.len(),
        total,
        failures
            .iter()
            .map(|(_, failure)| failure.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    );
    println!("{passed} conformance cases passed");
}

/// The family a case belongs to, for the report: its recording prefix, or `other`.
fn family(name: &str) -> &'static str {
    if name.starts_with("lang-") {
        "lang-*"
    } else if name.starts_with("std-") {
        "std-*"
    } else if name.starts_with("boundary-") {
        "boundary-*"
    } else if name.starts_with("bench-") {
        "bench-*"
    } else {
        "other"
    }
}

/// The reference's `same`: numbers compare by value, so `3` equals `3.0`, and object keys compare in
/// order.
fn same(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => x.as_f64() == y.as_f64(),
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|((kx, vx), (ky, vy))| kx == ky && same(vx, vy))
        }
        _ => a == b,
    }
}
