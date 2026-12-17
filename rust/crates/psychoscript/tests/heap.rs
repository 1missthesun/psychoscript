//! `Limits::max_heap_bytes`: a run stops with `MemoryLimitExceeded` once what it can still reach is over the limit,
//! in the size model it shares with the reference (`heap.rs`, `src/runtime/heap.ts` in the reference); garbage never counts.

#![cfg(feature = "compiler")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use psychoscript::{DiagnosticKind, HostFunction, HostValue, Limits, Runtime};
use serde_json::json;

mod support;

fn capped(bytes: u64) -> Runtime {
    Runtime::make().limits(Limits {
        max_heap_bytes: Some(bytes),
        ..Limits::default()
    })
}

/// A capped runtime whose host `sink` counts how often the program reaches it.
fn capped_with_sink(bytes: u64) -> (Runtime, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let rt = capped(bytes).globals(move |_| {
        let seen = seen.clone();
        [(
            "sink",
            HostFunction::new(move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                HostValue::Undefined
            }),
        )]
    });
    (rt, calls)
}

/// The programs `tests/cases/heap-limit-*.js`, each under its cap: what it returns or how it fails, and what it logs.
#[test]
fn programs() {
    macro_rules! case {
        ($name:literal, $cap:expr, $expected:expr, $logs:expr) => {
            support::check(
                &capped($cap),
                $name,
                include_str!(concat!("cases/", $name, ".js")),
                $expected,
                $logs,
            )
        };
    }
    use DiagnosticKind::MemoryLimitExceeded as Over;
    case!(
        "heap-limit-async-calls",
        262_144,
        Ok(json!([20000, 20000, 20000, 20000])),
        &[]
    );
    case!("heap-limit-bulk-growth", 4_194_304, Err(Over), &[]);
    case!("heap-limit-collections", 2_000_000, Err(Over), &[]);
    case!("heap-limit-exact-over", 216_079, Err(Over), &[]);
    case!("heap-limit-exact-under", 216_080, Ok(json!(1000)), &[]);
    case!(
        "heap-limit-garbage",
        1_000_000,
        Ok(json!([150000, 4000])),
        &[]
    );
    case!("heap-limit-growth", 1_000_000, Err(Over), &["start"]);
    case!("heap-limit-result", 1_000_000, Err(Over), &[]);
    case!("heap-limit-top-level-over", 16_063, Err(Over), &[]);
    case!("heap-limit-top-level-under", 16_064, Ok(json!(1)), &[]);
}

#[test]
fn programs_in_the_round_trip_mode() {
    support::in_round_trip_mode("programs");
}

fn kind(rt: &Runtime, code: &str) -> DiagnosticKind {
    rt.execute(code).result.unwrap_err().kind
}

#[test]
fn a_growing_heap_stops_the_run_and_no_handler_sees_it() {
    let rt = capped(1_000_000);
    let o = rt.execute(
        "console.log('start'); try { const a = []; while (true) a.push({ n: a.length }) } catch (e) { return 'caught' } finally { console.log('finally') }",
    );
    let error = o.result.unwrap_err();
    assert_eq!(error.kind, DiagnosticKind::MemoryLimitExceeded);
    assert_eq!(
        error.message_lossy(),
        "Execution exceeded its memory limit of 1000000 bytes."
    );
    assert_eq!(error.location, None);
    assert_eq!(o.logs.len(), 1);
    for code in [
        "const m = new Map(); for (let i = 0; ; i++) m.set('k' + i, i)",
        "let s = ''; for (let i = 0; ; i++) s += 'abcdefgh'",
        "const a = []; while (true) { a.push(new Array(100)); await null }",
        "const o = {}; for (let i = 0; ; i++) o['k' + i] = i",
    ] {
        assert_eq!(
            kind(&rt, code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
}

#[test]
fn garbage_is_collected_and_does_not_count() {
    // About 60 MB allocated in all, under a 1 MB limit: each object and string is garbage by the next iteration.
    let rt = capped(1_000_000);
    let o = rt.execute(
        "let n = 0; for (let i = 0; i < 300000; i++) { const o = { i, s: 'x' + i, a: [i, i, i] }; n += o.a.length } return n",
    );
    assert_eq!(o.result.unwrap(), json!(900000));
    // A large live set that churns stays as large.
    let o = rt.execute(
        "let kept = []; for (let round = 0; round < 50; round++) { kept = []; for (let i = 0; i < 5000; i++) kept.push({ round, i }) } return kept.length",
    );
    assert_eq!(o.result.unwrap(), json!(5000));
}

#[test]
fn the_heap_is_measured_in_the_shared_size_model() {
    // An array of 1000 holes: 64 bytes for the object and 16 per element, all the run keeps when it ends.
    let code = "Math.kept = new Array(1000); return 1";
    assert_eq!(capped(16_064).execute(code).result.unwrap(), json!(1));
    assert_eq!(
        kind(&capped(16_063), code),
        DiagnosticKind::MemoryLimitExceeded
    );
    // A string counts once however often it is kept: 16 bytes and 2 per code unit.
    let code = "Math.kept = new Array(1000).fill('y'.repeat(100000)); return 1";
    assert_eq!(capped(216_080).execute(code).result.unwrap(), json!(1));
    assert_eq!(
        kind(&capped(216_079), code),
        DiagnosticKind::MemoryLimitExceeded
    );
    // The value a run returns is measured when it ends.
    assert_eq!(
        kind(&capped(1_000_000), "return 'x'.repeat(600000)"),
        DiagnosticKind::MemoryLimitExceeded
    );
    assert!(
        capped(1_000_000)
            .execute("return 'x'.repeat(400000)")
            .result
            .is_ok()
    );
}

#[test]
fn the_body_s_own_bindings_count_as_it_ends() {
    let code = "const kept = new Array(1000); return 1";
    assert_eq!(capped(16_064).execute(code).result.unwrap(), json!(1));
    assert_eq!(
        kind(&capped(16_063), code),
        DiagnosticKind::MemoryLimitExceeded
    );
    for code in [
        "const kept = []; for (let i = 0; i < 16; i++) kept.push(new Array(1 << 16).fill(i)); return kept.length",
        "const block = 'x'.repeat(1 << 15); const kept = []; for (let i = 0; i < 128; i++) kept.push(block + i); return kept.length",
        "const kept = []; await (async () => { await 0; kept.push(new Array(1 << 18)) })(); return kept.length",
    ] {
        assert_eq!(
            kind(&capped(4_000_000), code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
}

#[test]
fn bulk_growth_is_charged_as_it_happens() {
    // Each grows its heap far over the limit and lets it go before it ends: only a measurement on the way stops it.
    let big = "const big = new Array(4096).fill(0)";
    let block = "const block = 'x'.repeat(32768)";
    let props = "const props = {}; for (let k = 0; k < 2048; k++) props['p' + k] = k";
    for (setup, grown) in [
        (block, "block + i"),
        (block, "`${block}${i}`"),
        (big, "[...big]"),
        (big, "(() => { const t = []; t.push(...big); return t })()"),
        (
            big,
            "(() => { const t = []; t.unshift(...big); return t })()",
        ),
        (
            big,
            "(() => { const t = []; t.splice(0, 0, ...big); return t })()",
        ),
        ("", "(() => { const t = []; t.length = 4096; return t })()"),
        ("", "(() => { const t = []; t[4095] = i; return t })()"),
        (props, "Object.assign({}, props)"),
        (props, "({ ...props })"),
    ] {
        let code = format!(
            "{setup}; let keep = []; for (let i = 0; i < 2048; i++) keep.push({grown}); keep = null; return 1"
        );
        assert_eq!(
            kind(&capped(4_194_304), &code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
}

#[test]
fn a_run_handing_calls_to_the_host_is_measured_too_before_they_start() {
    let started = Arc::new(AtomicUsize::new(0));
    let count = started.clone();
    let rt = capped(1_000_000).globals(move |_| {
        let count = count.clone();
        [(
            "later",
            HostFunction::new_async(move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
                async { Ok(HostValue::from(1.0)) }
            }),
        )]
    });
    let o = rt.execute("const a = new Array(100000); await later(); return a.length");
    assert_eq!(
        o.result.unwrap_err().kind,
        DiagnosticKind::MemoryLimitExceeded
    );
    assert_eq!(started.load(Ordering::Relaxed), 0);
}

#[test]
fn no_limit_by_default() {
    let o = Runtime::make()
        .execute("const a = []; for (let i = 0; i < 100000; i++) a.push({ i }); return a.length");
    assert_eq!(o.result.unwrap(), json!(100000));
}

#[test]
#[should_panic(expected = "maxHeapBytes must be a safe integer greater than or equal to 1.")]
fn a_zero_limit_is_refused() {
    let _ = capped(0);
}

#[test]
fn finished_async_functions_dont_pile_up() {
    // Each call's record and promise go once it has finished: 100,000 calls fit in 256 KB.
    let rt = capped(256 * 1024);
    for code in [
        "let resolveNext = null; const frame = async () => new Promise((r) => { resolveNext = r }); let i = 0; async function main() { while (i < 100000) { const p = frame(); resolveNext(i); await p; i++ } return i } return await main()",
        "let resolveNext = null; const frame = () => new Promise((r) => { resolveNext = r }); let i = 0; async function main() { while (i < 100000) { const p = frame(); resolveNext(i); await p; i++ } return i } return await main()",
        "const f = async () => 1; let i = 0; while (i < 100000) { await f(); i++ } return i",
        "const f = async (i) => { try { await null; throw new Error('x' + i) } catch (e) { return i } }; let i = 0; while (i < 100000) { await f(i); i++ } return i",
    ] {
        let result = rt.execute(code).json().map_err(|d| d.message_lossy());
        assert_eq!(result, Ok(json!(100000)), "{code}");
    }
}

#[test]
fn huge_dynamic_property_keys_trip_memory_limit() {
    let rt = capped(2 * 1024 * 1024);
    for code in [
        r#"const o = {}; for (let i = 0; i < 1000; i++) o["x".repeat(500_000) + i] = 1; return Object.keys(o).length"#,
        r#"const e = new Error("e"); for (let i = 0; i < 1000; i++) e["x".repeat(500_000) + i] = 1; return 1"#,
        r#"for (let i = 0; i < 1000; i++) Math["x".repeat(500_000) + i] = 1; return 1"#,
    ] {
        assert_eq!(
            kind(&rt, code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
}

#[test]
fn strings_a_program_stores_on_built_ins_count() {
    // The built-in objects are the runtime's own, but a string the program puts on one is the program's: a huge one
    // is over the limit rather than invisible to the measurement.
    let rt = capped(1_000_000);
    for code in [
        "Object.prototype.x = 'a'.repeat(5_000_000); return 1",
        "Array.prototype.x = 'a'.repeat(5_000_000); return 1",
        "Math.x = 'a'.repeat(5_000_000); return 1",
    ] {
        assert_eq!(
            kind(&rt, code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
    // Under the limit the same string is kept, and the built-in's own names and texts still count nothing.
    assert_eq!(
        capped(1_000_000)
            .execute("Object.prototype.x = 'a'.repeat(100_000); return Object.prototype.x.length")
            .result
            .unwrap(),
        json!(100000)
    );
}

#[test]
fn log_lines_are_counted_and_capped() {
    // Logging forever under a heap limit stops the run: the lines the VM keeps count against it.
    assert_eq!(
        kind(
            &capped(1_000_000),
            "for (;;) console.log('x'.repeat(10_000))"
        ),
        DiagnosticKind::MemoryLimitExceeded
    );
    // With an output limit, the VM keeps only the lines that fit, and the report still counts every line logged.
    let rt = Runtime::make().limits(Limits {
        max_output_bytes: Some(500),
        ..Limits::default()
    });
    let o = rt.execute("for (let i = 0; i < 10; i++) console.log('x'.repeat(100))");
    assert!(o.truncated);
    assert_eq!(o.logs.len(), 5);
    assert_eq!(o.logs[4], "[logs truncated: showing 4 of 10 lines]");
    assert!(
        o.logs[..4]
            .iter()
            .all(|l| l.as_str().is_some_and(|s| s.len() == 100))
    );
    // Capped, a log bomb stays well under a heap limit instead of growing the VM without bound.
    let o = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(1000),
            max_heap_bytes: Some(2_000_000),
            ..Limits::default()
        })
        .execute("for (let i = 0; i < 10_000; i++) console.log('x'.repeat(100)); return 1");
    assert_eq!(o.result.unwrap(), json!(1));
    assert!(o.truncated);
    assert!(o.logs.len() <= 10, "{:?}", o.logs.len());
    assert!(
        o.logs
            .last()
            .and_then(|l| l.as_str())
            .is_some_and(|s| s.starts_with("[logs truncated: showing "))
    );
}

#[test]
fn storage_allocations_are_admitted_before_they_allocate() {
    // A buffer far over the limit fails as a memory limit without the allocator seeing the bytes.
    let rt = capped(1_000_000);
    for code in [
        "new ArrayBuffer(50_000_000); return 1",
        "new Uint8Array(9_000_000); return 1",
        "new Float64Array(10_000_000); return 1",
        "Buffer.alloc(9_000_000); return 1",
        "Buffer.allocUnsafe(9_000_000); return 1",
    ] {
        assert_eq!(
            kind(&rt, code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
    // What fits under the limit is allocated and measured as its bytes.
    assert_eq!(
        capped(1_000_000)
            .execute("const b = new Uint8Array(400_000); b[1] = 7; return [b.length, b[1]]")
            .result
            .unwrap(),
        json!([400000, 7])
    );
}

#[test]
fn run_heap_bytes_reports_last_measured_reachable_bytes_without_gc_stats() {
    use std::sync::{Mutex, OnceLock};

    let sample_at_tick = |rt: Runtime, code: &str| {
        let samples = Arc::new(Mutex::new(Vec::new()));
        let seen = samples.clone();
        let rt = rt.globals(move |run| {
            let (run, seen) = (run.clone(), seen.clone());
            [(
                "tick",
                HostFunction::new_async(move |_, _| {
                    seen.lock().unwrap().push(run.heap_bytes());
                    async { Ok(HostValue::Undefined) }
                }),
            )]
        });
        assert!(rt.execute(code).result.is_ok());
        samples.lock().unwrap().clone()
    };

    assert_eq!(
        sample_at_tick(Runtime::make(), "await tick(); return 1"),
        [None]
    );

    // `measure_heap` measures at the waits, without a limit or under one too large to be due.
    for rt in [Runtime::make(), capped(1 << 40)] {
        let samples = sample_at_tick(
            rt.measure_heap(true),
            "const small = [1, 2, 3]; await tick();
             const big = new Array(200_000).fill(0);
             for (let i = 0; i < 4; i++) new Array(40_000).fill(i);
             await tick(); return small.length + big.length",
        );
        assert!(
            matches!(samples[0], Some(b) if b > 0 && b < 100_000),
            "{samples:?}"
        );
        assert!(
            matches!((samples[0], samples[1]), (Some(a), Some(b)) if b > a),
            "{samples:?}"
        );
    }

    // A limit alone reports what it measures, both under and over it.
    for (cap, ok) in [(1 << 20, true), (4096, false)] {
        let handle = Arc::new(OnceLock::new());
        let keep = handle.clone();
        let rt = capped(cap).globals(move |run| {
            let _ = keep.set(run.clone());
            Vec::<(&str, HostValue)>::new()
        });
        let outcome = rt.execute("Math.kept = new Array(1000); return 1");
        let bytes = handle.get().unwrap().heap_bytes();
        if ok {
            assert_eq!(outcome.json().unwrap(), json!(1));
            assert!(matches!(bytes, Some(b) if b > 0 && b <= cap), "{bytes:?}");
        } else {
            assert_eq!(
                outcome.result.unwrap_err().kind,
                DiagnosticKind::MemoryLimitExceeded
            );
            assert!(matches!(bytes, Some(b) if b > cap), "{bytes:?}");
        }
    }
}

#[test]
fn weak_map_heap_limit_counts_live_keys_only() {
    // 50 distinct ~200 KB strings (~10 MB total) exceed the 1 MB limit when their keys stay live.
    assert_eq!(
        kind(
            &capped(1_000_000),
            r#"const wm = new WeakMap(); const keys = []; for (let i = 0; i < 50; i++) { const k = {}; keys.push(k); wm.set(k, "x".repeat(100_000) + i) } return keys.length"#,
        ),
        DiagnosticKind::MemoryLimitExceeded
    );
    // The exact same 50 distinct ~200 KB strings stay under the 1 MB limit when their keys are unreachable.
    let o = capped(1_000_000).execute(
        r#"const wm = new WeakMap(); for (let i = 0; i < 50; i++) wm.set({}, "x".repeat(100_000) + i); return 1"#,
    );
    assert_eq!(o.result.unwrap(), json!(1));
}

#[test]
fn snapshot_round_trip_preserves_builtin_and_dynamic_atom_accounting() {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    use psychoscript::{ProgramOptions, RunOutcome, from_bytes, to_bytes};

    // Exercise lazy built-in setup (RegExp + URL) before suspending deterministically, then verify that resuming from
    // snapshot bytes neither bills lazy built-in atoms nor drops dynamic property-key accounting. `heap()` is the run's
    // last measured heap size.
    let suspend_and_resume = |save: Runtime, resume: Runtime, code: &str| {
        let should_block = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let host = |rt: Runtime| {
            let (flag, tx) = (should_block.clone(), tx.clone());
            rt.globals(move |run| {
                let (flag, tx, run) = (flag.clone(), tx.clone(), run.clone());
                [
                    (
                        "pause",
                        HostFunction::new_async(move |_, _| {
                            let block = flag.swap(false, Ordering::SeqCst);
                            let tx = tx.clone();
                            async move {
                                if block {
                                    let _ = tx.send(());
                                    std::future::pending::<()>().await;
                                }
                                Ok(HostValue::Undefined)
                            }
                        })
                        .idempotent(),
                    ),
                    (
                        "heap",
                        HostFunction::new(move |_, _| {
                            run.heap_bytes()
                                .map_or(HostValue::Null, |b| HostValue::Number(b as f64))
                        }),
                    ),
                ]
            })
        };
        let (rt, resume) = (host(save), host(resume));
        let program = rt.program(code, &ProgramOptions::new());
        let suspender = program.suspender();
        let outcome = std::thread::scope(|s| {
            let h = s.spawn(move || {
                rx.recv().unwrap();
                suspender.suspend(None).unwrap();
            });
            let out = program.run_resumable().unwrap();
            h.join().unwrap();
            out
        });
        let RunOutcome::Suspended(saved) = outcome else {
            panic!("expected deterministic suspend");
        };
        let state = from_bytes(&to_bytes(&saved.state)).unwrap();
        resume.resume(&state).unwrap().run().unwrap()
    };

    // A tight cap with lazy built-ins loaded passes identically across snapshot round-trip.
    let ok_code = r#"
        const re = /abc/g
        const u = new URL("https://example.com/?a=1")
        const kept = new Array(1000)
        await pause()
        return [re.test("abc"), u.hostname, kept.length]
    "#;
    let rt_direct = capped(20_000).globals(|_| {
        [(
            "pause",
            HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) }).idempotent(),
        )]
    });
    assert_eq!(
        rt_direct.execute(ok_code).result.unwrap(),
        json!([true, "example.com", 1000])
    );
    assert_eq!(
        suspend_and_resume(capped(20_000), capped(20_000), ok_code)
            .result
            .unwrap(),
        json!([true, "example.com", 1000])
    );

    // Dynamic property keys created before/after suspend still trip MemoryLimitExceeded on resume.
    let oom_code = r#"
        const o = {}
        o["x".repeat(300_000) + 0] = 1
        await pause()
        for (let i = 1; i < 10; i++) o["x".repeat(300_000) + i] = 1
        return Object.keys(o).length
    "#;
    assert_eq!(
        suspend_and_resume(capped(1_000_000), capped(1_000_000), oom_code)
            .result
            .unwrap_err()
            .kind,
        DiagnosticKind::MemoryLimitExceeded
    );

    // A state saved without a meter counts the strings lazy built-in setup made as one saved with it: `require` sets up
    // `TextEncoder` once the loop freed strings, and `keys` holds its "utf-8" as a property key.
    let measured_code = r#"
        for (let i = 0; i < 300000; i++) String(i)
        const { TextEncoder } = require("util")
        const keys = {}
        keys[new TextEncoder().encoding] = 1
        await pause()
        const pad = new Array(100000).fill(0)
        await pause()
        return [heap(), Object.keys(keys).length, pad.length]
    "#;
    let measuring = || Runtime::make().measure_heap(true);
    let throughout = suspend_and_resume(measuring(), measuring(), measured_code)
        .json()
        .unwrap();
    let resumed = suspend_and_resume(Runtime::make(), measuring(), measured_code)
        .json()
        .unwrap();
    assert_eq!(resumed, throughout);
    assert!(
        throughout[0].as_u64().is_some_and(|b| b > 0),
        "{throughout}"
    );
}

#[test]
fn run_heap_bytes_in_the_round_trip_mode() {
    support::in_round_trip_mode(
        "run_heap_bytes_reports_last_measured_reachable_bytes_without_gc_stats",
    );
}

#[test]
fn duplicate_fresh_strings_trip_memory_limit() {
    let rt = capped(2 * 1024 * 1024);
    for code in [
        "const a = []; for (let i = 0; i < 500; i++) a.push('x'.repeat(10_000)); return a.length",
        "const p = 'x'.repeat(5_000); const a = []; for (let i = 0; i < 500; i++) a.push(p + p); return a.length",
    ] {
        assert_eq!(
            kind(&rt, code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }
}

#[test]
fn shared_string_counts_once_and_preserves_heap_bytes_across_snapshot_round_trip() {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    use psychoscript::{ProgramOptions, RunOutcome, from_bytes, to_bytes};

    const CAP: u64 = 2 * 1024 * 1024;
    let code = r#"
        const s = 'x'.repeat(10_000)
        const a = []
        for (let i = 0; i < 10_000; i++) a.push(s)
        Math.kept = a
        await pause()
        return a.length
    "#;

    // Direct run: the shared string is counted once (~180 KiB total, well under 2 MiB).
    let direct_run = Arc::new(Mutex::new(None));
    let keep = direct_run.clone();
    let rt_direct = capped(CAP).globals(move |run| {
        *keep.lock().unwrap() = Some(run.clone());
        [(
            "pause",
            HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) }).idempotent(),
        )]
    });
    assert_eq!(rt_direct.execute(code).json().unwrap(), json!(10_000));
    let direct_bytes = direct_run
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .heap_bytes()
        .unwrap();
    assert!(
        direct_bytes > 160_000 && direct_bytes < 256 * 1024,
        "expected shared string + 10k-element array (~180 KiB), got {direct_bytes}"
    );

    // Snapshot round-trip: suspending and resuming from bytes preserves sharing and identical heap_bytes().
    let should_block = Arc::new(AtomicBool::new(true));
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let make_rt = || {
        let (flag, tx) = (should_block.clone(), tx.clone());
        let handle = Arc::new(Mutex::new(None));
        let keep = handle.clone();
        let rt = capped(CAP).measure_heap(true).globals(move |run| {
            *keep.lock().unwrap() = Some(run.clone());
            let (flag, tx) = (flag.clone(), tx.clone());
            [(
                "pause",
                HostFunction::new_async(move |_, _| {
                    let block = flag.swap(false, Ordering::SeqCst);
                    let tx = tx.clone();
                    async move {
                        if block {
                            let _ = tx.send(());
                            std::future::pending::<()>().await;
                        }
                        Ok(HostValue::Undefined)
                    }
                })
                .idempotent(),
            )]
        });
        (rt, handle)
    };
    let (rt_save, _save_run) = make_rt();
    let (rt_resume, resume_run) = make_rt();
    let program = rt_save.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        let h = s.spawn(move || {
            rx.recv().unwrap();
            suspender.suspend(None).unwrap();
        });
        let out = program.run_resumable().unwrap();
        h.join().unwrap();
        out
    });
    let RunOutcome::Suspended(saved) = outcome else {
        panic!("expected deterministic suspend");
    };
    let state = from_bytes(&to_bytes(&saved.state)).unwrap();
    assert_eq!(
        rt_resume
            .resume(&state)
            .unwrap()
            .run()
            .unwrap()
            .json()
            .unwrap(),
        json!(10_000)
    );
    let resumed_bytes = resume_run
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .heap_bytes()
        .unwrap();
    assert_eq!(resumed_bytes, direct_bytes);
}

#[test]
fn large_bigints_trip_memory_limit_across_reachability_paths() {
    let rt = capped(1_000_000);
    for code in [
        // 100 distinct ~125 KB BigInts (~12.5 MB) in an array, dropped before return so mid-run charging must stop it.
        "let a = []; const base = 1n << 1_000_000n; for (let i = 0; i < 100; i++) a.push(base + BigInt(i)); a = null; return 1",
        // Closure-captured BigInts held through closure cells.
        "const a = []; const base = 1n << 1_000_000n; for (let i = 0; i < 20; i++) { const x = base + BigInt(i); a.push(() => x) } return a.length",
        // Error own-property BigInts.
        r#"const e = new Error("e"); const base = 1n << 1_000_000n; for (let i = 0; i < 20; i++) e["k" + i] = base + BigInt(i); return 1"#,
        // Function own-property BigInts.
        r#"function f() {} const base = 1n << 1_000_000n; for (let i = 0; i < 20; i++) f["k" + i] = base + BigInt(i); return 1"#,
        // WeakMap values with live keys.
        "const wm = new WeakMap(); const keys = []; const base = 1n << 1_000_000n; for (let i = 0; i < 20; i++) { const k = {}; keys.push(k); wm.set(k, base + BigInt(i)) } return keys.length",
    ] {
        assert_eq!(
            kind(&rt, code),
            DiagnosticKind::MemoryLimitExceeded,
            "{code}"
        );
    }

    // WeakMap values whose keys are unreachable stay under the cap.
    assert_eq!(
        rt.execute("const wm = new WeakMap(); const base = 1n << 1_000_000n; for (let i = 0; i < 20; i++) wm.set({}, base + BigInt(i)); return 1")
            .result
            .unwrap(),
        json!(1)
    );

    // A large BigInt literal (> 16 KB bits => 2065 bytes) loaded before snapshot_base counts when live,
    // and stays uncounted when only present in vm.consts.
    let zeros = "0".repeat(4096);
    let live_lit = format!("const x = 0x1{zeros}n; return x === 0n");
    assert_eq!(
        kind(&capped(1_024), &live_lit),
        DiagnosticKind::MemoryLimitExceeded
    );
    let dead_lit = format!("if (false) {{ const x = 0x1{zeros}n; return x === 0n }} return 1");
    assert_eq!(capped(1_024).execute(&dead_lit).result.unwrap(), json!(1));
}

#[test]
fn small_bigints_and_large_bigint_heap_bytes_across_snapshot_round_trip() {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    use psychoscript::{ProgramOptions, RunOutcome, from_bytes, to_bytes};

    // Small inline BigInts and <= 128-bit BigInts stay unbilled under a small cap.
    let small = capped(4_096).execute(
        "let s = 0n; for (let i = 0; i < 10_000; i++) s += 1n + BigInt(i); const a = 1n << 127n; const b = -(1n << 127n); return [Number(s), a + b === 0n]",
    );
    assert_eq!(small.result.unwrap(), json!([50_005_000, true]));

    // Exact boundary: 128-bit positive (BigNum::Large with bits() == 128) counts 0; 129-bit counts 16 + 17 = 33.
    assert_eq!(
        capped(16)
            .execute("const x = (1n << 128n) - 1n; return x > 0n")
            .result
            .unwrap(),
        json!(true)
    );
    assert_eq!(
        kind(&capped(32), "const x = 1n << 128n; return x > 0n"),
        DiagnosticKind::MemoryLimitExceeded
    );
    assert_eq!(
        capped(33)
            .execute("const x = 1n << 128n; return x > 0n")
            .result
            .unwrap(),
        json!(true)
    );

    // Run::heap_bytes() reflects live large BigInts (allocated and literal) accurately across snapshot round-trip.
    let zeros = "0".repeat(4096);
    let code = format!(
        r#"
        const big = 1n << 1_000_000n
        const lit = 0x1{zeros}n
        await pause()
        await pause()
        const h1 = heap()
        const big2 = big + 1n
        await pause()
        const h2 = heap()
        return [h1, h2, big2 - big === 1n, lit > 0n]
    "#
    );

    let suspend_and_resume = |save: Runtime, resume: Runtime, code: &str| {
        let should_block = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let host = |rt: Runtime| {
            let (flag, tx) = (should_block.clone(), tx.clone());
            rt.globals(move |run| {
                let (flag, tx, run) = (flag.clone(), tx.clone(), run.clone());
                [
                    (
                        "pause",
                        HostFunction::new_async(move |_, _| {
                            let block = flag.swap(false, Ordering::SeqCst);
                            let tx = tx.clone();
                            async move {
                                if block {
                                    let _ = tx.send(());
                                    std::future::pending::<()>().await;
                                }
                                Ok(HostValue::Undefined)
                            }
                        })
                        .idempotent(),
                    ),
                    (
                        "heap",
                        HostFunction::new(move |_, _| {
                            run.heap_bytes()
                                .map_or(HostValue::Null, |b| HostValue::Number(b as f64))
                        }),
                    ),
                ]
            })
        };
        let (rt, resume) = (host(save), host(resume));
        let program = rt.program(code, &ProgramOptions::new());
        let suspender = program.suspender();
        let outcome = std::thread::scope(|s| {
            let h = s.spawn(move || {
                rx.recv().unwrap();
                suspender.suspend(None).unwrap();
            });
            let out = program.run_resumable().unwrap();
            h.join().unwrap();
            out
        });
        let RunOutcome::Suspended(saved) = outcome else {
            panic!("expected deterministic suspend");
        };
        let state = from_bytes(&to_bytes(&saved.state)).unwrap();
        resume.resume(&state).unwrap().run().unwrap()
    };

    let measuring = || Runtime::make().measure_heap(true);
    let throughout = suspend_and_resume(measuring(), measuring(), &code)
        .json()
        .unwrap();
    let resumed = suspend_and_resume(Runtime::make(), measuring(), &code)
        .json()
        .unwrap();

    // 1n << 1_000_000n is 16 + ceil(1_000_001 / 8) = 125_017 bytes; lit is 16 + ceil(16_385 / 8) = 2_065 bytes.
    let one_big = 16 + 1_000_001u64.div_ceil(8);
    let lit_bytes = 16 + (4096 * 4 + 1u64).div_ceil(8);
    let h1 = throughout[0].as_u64().unwrap();
    let h2 = throughout[1].as_u64().unwrap();
    assert_eq!(throughout[2], json!(true));
    assert_eq!(throughout[3], json!(true));
    assert!(h1 >= one_big + lit_bytes, "h1={h1}");
    assert_eq!(h2 - h1, one_big, "h1={h1} h2={h2}");
    // Direct execution (no suspend) and resuming a state saved without a meter produce identical measurements.
    let direct = measuring()
        .globals(|run| {
            let run = run.clone();
            [
                (
                    "pause",
                    HostFunction::new_async(|_, _| async { Ok(HostValue::Undefined) }).idempotent(),
                ),
                (
                    "heap",
                    HostFunction::new(move |_, _| {
                        run.heap_bytes()
                            .map_or(HostValue::Null, |b| HostValue::Number(b as f64))
                    }),
                ),
            ]
        })
        .execute(&code)
        .json()
        .unwrap();
    assert_eq!(resumed, throughout);
    assert_eq!(direct, throughout);
}

#[test]
fn host_ctx_set_huge_key_trips_memory_limit() {
    use psychoscript::{ProgramOptions, Val};

    let mut session = capped(2 * 1024 * 1024)
        .live_session("undefined;", &ProgramOptions::new())
        .expect("live session");
    let huge_key = "h".repeat(1_500_000); // 3 MB UTF-16 > 2 MiB limit
    let err = session
        .enter(|ctx| {
            let obj = ctx.object();
            ctx.set_global("HOST_HUGE", obj).unwrap();
            let _ = ctx.set(obj, &huge_key, Val::num(1.0));
        })
        .expect_err("HostCtx::set with huge newly interned key should exceed memory limit");
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);

    // Re-setting an already-interned key must not double-charge or trip a tight cap.
    let mut reuse = capped(64 * 1024)
        .live_session("undefined;", &ProgramOptions::new())
        .expect("live session");
    let key = "k".repeat(20_000); // ~40 KiB UTF-16 < 64 KiB limit
    reuse
        .enter(|ctx| {
            let obj = ctx.object();
            ctx.set_global("HOST_OBJ", obj).unwrap();
            for i in 0..10 {
                ctx.set(obj, &key, Val::num(i as f64)).unwrap();
            }
        })
        .expect("reusing an already-interned key should stay within limit");
}

#[test]
fn json_stringify_flush_charges_heap_meter_debt() {
    // Shared 80k-char ASCII string (~160 KiB live) repeated 6x flushes ~480 KiB into `J_OUT`
    // (`Kind::Storage`) before `toJSON` runs (~640 KiB live > 512 KiB cap). Without charging
    // `out.len()` in `convert::flush`, `toJSON`'s throw unwinds `J_OUT` before any `heap_measure`.
    let code = r#"
        const chunk = "a".repeat(80_000);
        const stop = {
            toJSON() {
                let s = 0;
                for (let i = 0; i < 12_000; i++) s += i;
                throw new Error("aborted:" + s);
            },
        };
        try {
            JSON.stringify([chunk, chunk, chunk, chunk, chunk, chunk, stop]);
        } catch {}
        return "escaped";
    "#;
    assert_eq!(
        kind(&capped(512 * 1024), code),
        DiagnosticKind::MemoryLimitExceeded
    );
}

#[test]
fn numeric_and_bigint_keys_are_charged_as_they_are_made() {
    // The live objects are dropped before the run ends, so only the key strings' debt can make a
    // safe point measure the live heap while they are still held.
    let numeric = "let o = {};\nfor (let i = 0; i < 50000; i++) o[i] = 1;\no = null;\nreturn 1;";
    assert_eq!(
        kind(&capped(1_000_000), numeric),
        DiagnosticKind::MemoryLimitExceeded
    );
    let bigint = "let keep = [];\nconst base = 10n ** 5000n;\nfor (let i = 0; i < 300; i++) {\n  const o = {};\n  o[base + BigInt(i)] = 1;\n  keep.push(o);\n}\nkeep = null;\nreturn 1;";
    assert_eq!(
        kind(&capped(1_000_000), bigint),
        DiagnosticKind::MemoryLimitExceeded
    );
}

#[test]
fn single_call_key_generation_and_json_parse_bursts_trip_memory_limit() {
    let mut failures = Vec::new();
    let codes = [
        "const a = new Array(20000).fill(1);\nsink(Object.keys(a).length);\nreturn 'done';",
        "const a = new Array(20000).fill(1);\nsink(Object.getOwnPropertyNames(a).length);\nreturn 'done';",
        "const p = '[' + '{\"a\":1},'.repeat(11999) + '{\"a\":1}]';\nsink(JSON.parse(p).length);\nreturn 'done';",
    ];
    for code in codes {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let rt = capped(500_000).globals(move |_| {
            let seen = seen.clone();
            [(
                "sink",
                HostFunction::new(move |_, _| {
                    seen.fetch_add(1, Ordering::SeqCst);
                    HostValue::Undefined
                }),
            )]
        });
        let out = rt.execute(code);
        match &out.result {
            Err(error) if error.kind == DiagnosticKind::MemoryLimitExceeded => {}
            Err(error) => failures.push(format!(
                "expected MemoryLimitExceeded, got {:?}: {} for: {code}",
                error.kind,
                error.message_lossy()
            )),
            Ok(v) => failures.push(format!(
                "expected MemoryLimitExceeded, got Ok({v}) for: {code}"
            )),
        }
        if calls.load(Ordering::SeqCst) != 0 {
            failures.push(format!("sink ran for: {code}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn single_call_string_and_object_bursts_trip_memory_limit_before_sink() {
    let keys = (0..9000)
        .map(|i| format!("\"k{i}\":1"))
        .collect::<Vec<_>>()
        .join(",");
    let flat_json = format!(
        "const o = JSON.parse('{{{keys}}}');\nsink(Object.keys(o).length);\nreturn 'done';"
    );
    let codes = [
        "const parts = 'a,'.repeat(30000).split(',');\nsink(parts.length);\nreturn 'done';"
            .to_owned(),
        "const parts = '\\u00e9'.repeat(25000).split('');\nsink(parts.length);\nreturn 'done';"
            .to_owned(),
        "const s = 'a'.repeat(30000);\nconst m = s.match(/a/g);\nsink(m.length);\nreturn 'done';"
            .to_owned(),
        "const out = 'a'.repeat(30000).replace(/a/g, () => 'b');\nsink(out.length);\nreturn 'done';"
            .to_owned(),
        "const r = String.raw({ raw: '\\u00e9'.repeat(30000) });\nsink(r.length);\nreturn 'done';"
            .to_owned(),
        "const o = Object.assign({}, 'a'.repeat(15000));\nsink(o[0]);\nreturn 'done';"
            .to_owned(),
        "const e = Object.entries('a'.repeat(6000));\nsink(e.length);\nreturn 'done';"
            .to_owned(),
        "const k = Object.keys(new Array(15000).fill(1));\nsink(k.length);\nreturn 'done';"
            .to_owned(),
        "sink(Object.entries(new Array(4000).fill(1)).length);\nreturn 'done';".to_owned(),
        "sink(Object.getOwnPropertyDescriptors('a'.repeat(5000)) === null);\nreturn 'done';"
            .to_owned(),
        "sink('a,'.repeat(20000).split(/,/).length);\nreturn 'done';".to_owned(),
        "sink('a'.repeat(20000).match(/./g).length);\nreturn 'done';".to_owned(),
        "sink('a'.repeat(8000).matchAll(/./g) === null);\nreturn 'done';".to_owned(),
        "const r = String.raw({ raw: 'a'.repeat(35000) });\nsink(r.length);\nreturn 'done';"
            .to_owned(),
        "const a = Array.from('\\u00e9'.repeat(18000));\nsink(a.length);\nreturn 'done';"
            .to_owned(),
        "const d = Object.getOwnPropertyDescriptors('a'.repeat(6000));\nsink(Object.keys(d).length);\nreturn 'done';"
            .to_owned(),
        flat_json,
    ];
    let mut failures = Vec::new();
    for code in codes {
        let (rt, calls) = capped_with_sink(500_000);
        let out = rt.execute(&code);
        match &out.result {
            Err(error) if error.kind == DiagnosticKind::MemoryLimitExceeded => {}
            Err(error) => failures.push(format!(
                "expected MemoryLimitExceeded, got {:?}: {} for: {code}",
                error.kind,
                error.message_lossy()
            )),
            Ok(v) => failures.push(format!(
                "expected MemoryLimitExceeded, got Ok({v}) for: {code}"
            )),
        }
        if calls.load(Ordering::SeqCst) != 0 {
            failures.push(format!("sink ran for: {code}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn overwritten_duplicate_json_keys_are_not_retained_by_the_parser() {
    let out = capped(500_000)
        .execute("return JSON.parse('{' + '\"a\":[],'.repeat(20000) + '\"a\":1}').a;");
    assert_eq!(out.result.unwrap(), json!(1));
}

#[test]
fn split_heap_limit_stops_before_an_async_host_call() {
    let started = Arc::new(AtomicUsize::new(0));
    let seen = started.clone();
    let rt = capped(500_000).globals(move |_| {
        let seen = seen.clone();
        [(
            "asink",
            HostFunction::new_async(move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                async { Ok(HostValue::Undefined) }
            }),
        )]
    });
    let out = rt.execute(
        "const parts = 'a,'.repeat(23500).split(',');\nawait asink(parts.length);\nreturn 'done';",
    );
    assert_eq!(
        out.result.unwrap_err().kind,
        DiagnosticKind::MemoryLimitExceeded
    );
    assert_eq!(started.load(Ordering::SeqCst), 0);
}

#[test]
fn string_spread_and_array_from_trip_heap_limit_before_sink() {
    let mut failures = Vec::new();
    for code in [
        "sink([...'\\u00e9'.repeat(70000)].length);\nreturn 'done';",
        "sink(Array.from('\\u00e9'.repeat(70000)).length);\nreturn 'done';",
    ] {
        let (rt, calls) = capped_with_sink(500_000);
        let out = rt.execute(code);
        match &out.result {
            Err(error) if error.kind == DiagnosticKind::MemoryLimitExceeded => {}
            Err(error) => failures.push(format!(
                "expected MemoryLimitExceeded, got {:?}: {} for: {code}",
                error.kind,
                error.message_lossy()
            )),
            Ok(v) => failures.push(format!(
                "expected MemoryLimitExceeded, got Ok({v}) for: {code}"
            )),
        }
        if calls.load(Ordering::SeqCst) != 0 {
            failures.push(format!("sink ran for: {code}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn reused_string_slots_trip_memory_limit_without_arena_growth() {
    use psychoscript::ProgramOptions;

    // Pre-allocate `SLOTS` (12,000 * 16 B = 192 KiB live under a 320 KiB cap), churn dead strings
    // behind a pinned tail string so GC sweeps them into `StrGc::free` without truncating `bufs`,
    // settle `live`, then overwrite `SLOTS[i]` with distinct empty strings (`2 * len == 0`, 0 fuel).
    // Each reused slot still costs `STRING_BYTES` (16 B), pushing live heap to ~384 KiB > 320 KiB.
    let mut session = capped(320 * 1024)
        .live_session("undefined;", &ProgramOptions::new())
        .expect("live session");
    session
        .enter(|ctx| {
            let v = ctx
                .eval_module(
                    r#"
                    const slots = new Array(12_000).fill(null);
                    for (let i = 0; i < 16_000; i++) {
                        let tmp = "dead_" + i;
                        if (tmp.length === 0) return tmp;
                    }
                    const pin = "tail_pin_" + 1;
                    return { slots, pin };
                    "#,
                    "setup.js",
                )
                .unwrap();
            ctx.set_global("STATE", v).unwrap();
        })
        .unwrap();
    // Drive incremental GC to finish sweeping the dead strings and trigger a measurement to zero debt.
    for r in 0..8 {
        session
            .enter(|ctx| {
                let _ = ctx
                    .eval_module(
                        &format!("for (let i = 0; i < 500; i++) {{ let t = 'w{r}_' + i; }}"),
                        "warm.js",
                    )
                    .unwrap();
            })
            .unwrap();
    }
    let err = session
        .enter(|ctx| {
            let state = ctx.get_global("STATE").unwrap();
            let slots = ctx.get(state, "slots").unwrap();
            for i in 0..12_000u32 {
                let empty = ctx.string("");
                ctx.set_index(slots, i, empty).unwrap();
            }
        })
        .expect_err("reused empty string slots should charge STRING_BYTES and trip memory limit");
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);
}
