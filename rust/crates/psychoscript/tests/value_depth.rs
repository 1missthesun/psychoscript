//! `Limits::max_value_depth`, and that every conversion of a value between the program and the host fits the stack a
//! run has at depth 200 (a view of about 100 nested nodes) and at the bound. These conversions recurse once a level;
//! a native stack overflow aborts this test process instead of failing a test. `bench/examples/value_stack_probe.rs`
//! measures what each needs per level.

#![cfg(feature = "compiler")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use psychoscript::{
    Data, DurableFunction, HostError, HostFunction, HostResult, HostValue, Limits,
    MAX_VALUE_DEPTH_LIMIT, Namespace, ProgramOptions, RunOutcome, Runtime, Snapshot, from_bytes,
    to_bytes,
};
use serde_json::json;

/// The live-run thread of the mobile wrapper.
const MOBILE_THREAD: usize = 1 << 20;
/// Half of it, as margin.
const HALF: usize = 512 << 10;
/// The thread a run moves to past 1 ms of compute: the run's stack budget and room beyond it.
const WORKER_THREAD: usize = 768 << 10;
/// Deeper than a recursive drop of a `HostValue` gets on a thread's usual stack.
const DEEPEST: usize = 100_000;

/// A program value nested `depth` levels: objects and arrays in turn around a number.
fn build(depth: usize) -> String {
    format!("let v = 0; for (let i = 0; i < {depth}; i++) v = i % 2 ? [v] : {{ c: v }};")
}

/// The same as host data.
fn host(depth: usize) -> HostValue {
    let mut v = HostValue::Number(0.0);
    for i in 0..depth {
        v = if i % 2 == 1 {
            HostValue::array([v])
        } else {
            HostValue::object([("c", v)])
        };
    }
    v
}

/// The same as JSON.
fn json_of(depth: usize) -> serde_json::Value {
    let mut v = json!(0);
    for i in 0..depth {
        v = if i % 2 == 1 {
            json!([v])
        } else {
            json!({ "c": v })
        };
    }
    v
}

fn limited(depth: usize) -> Limits {
    Limits {
        max_value_depth: Some(depth),
        ..Limits::default()
    }
}

/// Runs `f` on a thread with `stack` bytes of stack.
fn on_stack<T: Send + 'static>(stack: usize, f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

/// Every conversion at `depth`, each as the host sees it.
fn every_path(depth: usize) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = seen.clone();
    let rt = Runtime::make().limits(limited(depth)).globals(move |_| {
        let kept = kept.clone();
        [
            (
                "take",
                HostFunction::new(move |args, _| {
                    // A host reads its argument as JSON too. Kept by move: a clone would recurse on this stack too.
                    let json = args[0].to_json();
                    let arg = args.into_iter().next().unwrap_or_default();
                    kept.lock().unwrap().push((arg, json));
                    HostValue::Undefined
                }),
            ),
            ("give", HostFunction::new(move |_, _| host(depth))),
        ]
    });
    let code = build(depth);
    // A host call's argument, and what a host call returns.
    let outcome = rt.execute(format!("{code} take(v); const g = give(); return 1").as_str());
    assert!(outcome.result.is_ok(), "{depth}: {:?}", outcome.result);
    let (arg, json) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(
        arg.to_json(),
        Some(json_of(depth)),
        "the argument at {depth} arrived whole"
    );
    assert_eq!(json, Some(json_of(depth)));
    // The result, as data, JSON and JSON text.
    let outcome = rt.execute(format!("{code} return v").as_str());
    assert_eq!(outcome.json().unwrap(), json_of(depth));
    let text = outcome.result.unwrap().to_json_string();
    assert_eq!(text, json_of(depth).to_string());
    // A result the walk copies, as it holds a promise.
    let outcome =
        rt.execute(format!("{} return [Promise.resolve(1), v]", build(depth - 1)).as_str());
    assert_eq!(outcome.json().unwrap(), json!([1, json_of(depth - 1)]));
    // `JSON.stringify` in the program.
    let outcome = rt.execute(format!("{code} return JSON.stringify(v)").as_str());
    assert_eq!(outcome.json().unwrap(), json!(json_of(depth).to_string()));
    // A call's argument saved with the run, read back, and given to the call again on resume.
    assert_eq!(resumed_argument(depth).to_json(), Some(json_of(depth)));
}

/// Suspends a run while an idempotent call holding a value `depth` deep is in progress, and resumes it from bytes:
/// what the call gets again.
fn resumed_argument(depth: usize) -> HostValue {
    let (started, ready) = mpsc::channel();
    let pending = Runtime::make().limits(limited(depth)).globals(move |_| {
        let started = started.clone();
        [(
            "wait",
            HostFunction::new_async(move |_, _| {
                let _ = started.send(());
                std::future::pending()
            })
            .idempotent(),
        )]
    });
    let code = format!("{} await wait(v); return 1", build(depth));
    let program = pending.program(code.as_str(), &ProgramOptions::new());
    let state = suspend(program, ready);
    let state = from_bytes(&to_bytes(&state)).unwrap();
    let (got, arg) = mpsc::channel();
    let answering = Runtime::make().limits(limited(depth)).globals(move |_| {
        let got = got.clone();
        [(
            "wait",
            HostFunction::new_async(move |args, _| {
                let _ = got.send(args.into_iter().next().unwrap_or_default());
                async { Ok(HostValue::Undefined) }
            })
            .idempotent(),
        )]
    });
    let outcome = answering.resume(&state).unwrap().run().unwrap();
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    arg.recv().unwrap()
}

/// Suspends `program` once `ready` says its call has started.
fn suspend<T: Send>(program: psychoscript::Program, ready: mpsc::Receiver<T>) -> Snapshot {
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            ready.recv().unwrap();
            for _ in 0..1000 {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => std::thread::sleep(Duration::from_millis(1)),
                    _ => break,
                }
            }
        });
        program.run_resumable().unwrap()
    });
    match outcome {
        RunOutcome::Suspended(s) => s.state,
        RunOutcome::Done(o) => panic!("the run ended: {:?}", o.result),
    }
}

#[test]
fn every_conversion_at_depth_200_fits_the_mobile_thread() {
    on_stack(MOBILE_THREAD, || every_path(200));
}

#[test]
fn every_conversion_at_depth_200_fits_half_of_it() {
    on_stack(HALF, || every_path(200));
}

#[test]
fn every_conversion_at_the_bound_fits_the_worker_thread() {
    on_stack(WORKER_THREAD, || every_path(MAX_VALUE_DEPTH_LIMIT));
}

#[test]
fn values_one_level_past_the_limit_fail_each_way() {
    for depth in [1, 32, 200, MAX_VALUE_DEPTH_LIMIT] {
        let rt = Runtime::make().limits(limited(depth)).globals(move |_| {
            [
                ("take", HostFunction::new(|_, _| HostValue::Undefined)),
                ("give", HostFunction::new(move |_, _| host(depth + 1))),
            ]
        });
        let code = build(depth + 1);
        let message = |code: &str| rt.execute(code).result.unwrap_err().message_lossy();
        assert!(message(&format!("{code} take(v)")).starts_with(&format!(
            "TypeError: Argument 1 to take exceeds the maximum value depth of {depth}."
        )));
        let returned = message("give()");
        assert!(returned.starts_with("TypeError: give"), "{returned}");
        assert!(returned.contains(&format!(" exceeds the maximum value depth of {depth}.")));
        assert_eq!(
            message(&format!("{code} return v")),
            format!("RangeError: Value exceeds the maximum depth of {depth}.")
        );
        assert!(
            message(&format!("{code} JSON.stringify(v)")).starts_with(&format!(
                "RangeError: Value exceeds the maximum depth of {depth}."
            ))
        );
    }
}

#[test]
#[should_panic(expected = "maxValueDepth must be an integer from 1 to 256.")]
fn a_depth_of_0_is_refused() {
    let _ = Runtime::make().limits(limited(0));
}

#[test]
#[should_panic(expected = "maxValueDepth must be an integer from 1 to 256.")]
fn a_depth_past_the_bound_is_refused() {
    let _ = Runtime::make().limits(limited(MAX_VALUE_DEPTH_LIMIT + 1));
}

/// Data nested `n` levels deep: arrays around a number.
fn deep(n: usize) -> Data {
    let mut d = Data::Number(0.into());
    for _ in 0..n {
        d = Data::Array(vec![d]);
    }
    d
}

/// How deep `deep` nested data is, `None` for other data, and takes it apart without recursing.
fn depth_of(mut d: Data) -> Option<usize> {
    let mut n = 0;
    while let Data::Array(mut items) = d {
        d = items.pop()?;
        n += 1;
    }
    (d == Data::Number(0.into())).then_some(n)
}

/// A runtime whose `mark` sets the run's metadata `metadata` levels deep and whose `job` is a durable call holding data
/// `data` levels deep: its wait sends how deep the data it got is, and then holds or returns 1.
fn holding(
    metadata: usize,
    data: usize,
    hold: bool,
    waited: mpsc::Sender<Option<usize>>,
) -> Runtime {
    Runtime::make().globals(move |run| {
        let (run, waited) = (run.clone(), waited.clone());
        [
            (
                "mark",
                HostValue::from(HostFunction::new(move |_, _| {
                    run.set_metadata(deep(metadata));
                    HostValue::Undefined
                })),
            ),
            (
                "job",
                DurableFunction::new(
                    move |_, _| async move { Ok(deep(data)) },
                    move |d, _| {
                        let _ = waited.send(depth_of(d));
                        async move {
                            if hold {
                                std::future::pending::<()>().await;
                            }
                            Ok(HostValue::Number(1.0))
                        }
                    },
                    |_, _| async {},
                )
                .into(),
            ),
        ]
    })
}

/// Suspends `mark(); return await job()` with `holding` once `job` waits, moves the state through bytes, and resumes it
/// in a fresh runtime: how deep the data the call waits on again is, and the run's metadata at its end.
fn moved_through_bytes(metadata: usize, data: usize) -> (Option<usize>, Option<usize>) {
    let (waiting, started) = mpsc::channel();
    let rt = holding(metadata, data, true, waiting);
    let program = rt.program("mark(); return await job()", &ProgramOptions::new());
    let state = from_bytes(&to_bytes(&suspend(program, started))).unwrap();
    let (waiting, waited) = mpsc::channel();
    let outcome = holding(0, 0, false, waiting)
        .resume(&state)
        .unwrap()
        .run()
        .unwrap();
    assert_eq!(outcome.result.unwrap(), Data::Number(1.into()));
    (waited.recv().unwrap(), depth_of(outcome.metadata))
}

/// A durable call's data and the run's metadata are the host's, never values that cross into the program, so they
/// may nest past the bound `Limits::max_value_depth` has, and past the JSON reader's nesting limit (128): a suspend
/// saves them flat, so they move through bytes as deep as a run holds them (`snapshot.rs` saves and reads them at any
/// depth without recursing, and the run copies and drops a durable call's data without recursing).
#[test]
fn host_data_nested_past_the_bound_moves_through_bytes() {
    for n in [126, MAX_VALUE_DEPTH_LIMIT + 1, 2_000, 100_000] {
        assert_eq!(moved_through_bytes(0, n), (Some(n), Some(0)), "data {n}");
        assert_eq!(
            moved_through_bytes(n, 0),
            (Some(0), Some(n)),
            "metadata {n}"
        );
    }
}

/// A durable call's data is the host's: the run copies it, for a suspend, and drops the copy without recursing.
#[test]
fn a_durable_call_holds_data_of_any_depth() {
    let (waited, depth) = mpsc::channel();
    let result = on_stack(HALF, move || {
        let rt = holding(0, 1_000_000, false, waited);
        rt.execute("return await job()").result.unwrap()
    });
    assert_eq!(
        (result, depth.recv().unwrap()),
        (Data::Number(1.into()), Some(1_000_000))
    );
}

/// A runtime whose `give` returns a value `depth` deep, saying so on `given` (a resumed run must not call it again),
/// and whose `held` is true while `hold` is.
fn giving(depth: usize, hold: Arc<AtomicBool>, given: Option<mpsc::Sender<()>>) -> Runtime {
    Runtime::make()
        .limits(limited(MAX_VALUE_DEPTH_LIMIT))
        .globals(move |_| {
            let (hold, given) = (hold.clone(), given.clone());
            [
                (
                    "give",
                    HostFunction::new_async(move |_, _| {
                        let given = given.clone().expect("called again on resume");
                        async move {
                            let _ = given.send(());
                            Ok(host(depth))
                        }
                    }),
                ),
                (
                    "held",
                    HostFunction::new(move |_, _| HostValue::Bool(hold.load(Ordering::Relaxed))),
                ),
            ]
        })
}

/// What a host call returned is the host's until the program takes it, so a suspend before that saves it however
/// deep it is, and the program meets `Limits::max_value_depth` when it takes it, as it does without a suspend. The run
/// drops it without recursing, suspended or not.
#[test]
fn a_result_saved_before_the_program_takes_it_moves_through_bytes() {
    let code = r#"const p = give(); while (held()) {} try { await p; return "taken" } catch (e) { return String(e) }"#;
    for n in [
        MAX_VALUE_DEPTH_LIMIT,
        MAX_VALUE_DEPTH_LIMIT + 1,
        2_000,
        5_000,
        DEEPEST,
    ] {
        let unheld = || Arc::new(AtomicBool::new(false));
        let (given, _) = mpsc::channel();
        let expected = giving(n, unheld(), Some(given))
            .execute(code)
            .result
            .unwrap();
        let taken = n <= MAX_VALUE_DEPTH_LIMIT;
        let refused = format!(" exceeds the maximum value depth of {MAX_VALUE_DEPTH_LIMIT}.");
        let message = expected.as_string().unwrap().to_string_lossy();
        assert!(
            if taken {
                message == "taken"
            } else {
                message.ends_with(&refused)
            },
            "{n}: {message}"
        );
        let (given, ready) = mpsc::channel();
        let hold = Arc::new(AtomicBool::new(true));
        let rt = giving(n, hold.clone(), Some(given));
        let state = suspend(rt.program(code, &ProgramOptions::new()), ready);
        hold.store(false, Ordering::Relaxed);
        let state = from_bytes(&to_bytes(&state)).unwrap();
        let outcome = giving(n, unheld(), None)
            .resume(&state)
            .unwrap()
            .run()
            .unwrap();
        assert_eq!(outcome.result.unwrap(), expected, "{n}");
    }
}

/// Host calls whose value, `depth` deep, the program refuses: returned, thrown, held with functions a suspend keeps it
/// for, by an async function, and by a durable one; and an error whose cause it is.
fn refused(depth: usize) {
    let rt = Runtime::make()
        .limits(limited(MAX_VALUE_DEPTH_LIMIT))
        .globals(move |_| {
            [
                (
                    "give",
                    HostValue::from(HostFunction::new(move |_, _| host(depth))),
                ),
                (
                    "fail",
                    HostFunction::new(move |_, _| -> HostResult { Err(host(depth)) }).into(),
                ),
                (
                    "kept",
                    HostFunction::new(move |_, _| {
                        let f = HostFunction::new(|_, _| HostValue::Undefined);
                        HostValue::array([f.into(), host(depth)])
                    })
                    .snapshot(|v| Ok(v.clone()), |v| v)
                    .into(),
                ),
                (
                    "caused",
                    HostFunction::new(move |_, _| {
                        let mut e = HostError::new("deep");
                        e.cause = Some(Box::new(host(depth)));
                        HostValue::Error(Box::new(e))
                    })
                    .into(),
                ),
                (
                    "later",
                    HostFunction::new_async(move |_, _| async move { Ok(host(depth)) }).into(),
                ),
                (
                    "job",
                    DurableFunction::new(
                        |_, _| async { Ok(Data::Null) },
                        move |_, _| async move { Ok(host(depth)) },
                        |_, _| async {},
                    )
                    .into(),
                ),
            ]
        });
    // An error crosses without the cause it can't take.
    let outcome = rt.execute("const e = caused(); return [String(e), 'cause' in e]");
    assert_eq!(outcome.json().unwrap(), json!(["Error: deep", false]));
    let refusal = format!(" exceeds the maximum value depth of {MAX_VALUE_DEPTH_LIMIT}.");
    for call in ["give()", "fail()", "kept()", "await later()", "await job()"] {
        let outcome =
            rt.execute(format!("try {{ {call} }} catch (e) {{ return String(e) }}").as_str());
        let result = outcome.result.unwrap();
        let message = result.as_string().unwrap().to_string_lossy();
        assert!(message.ends_with(&refusal), "{call}: {message}");
    }
}

/// What a host call returns or throws is the host's, but the run drops it, without recursing: however deep it is, the
/// program gets its refusal and the process goes on.
#[test]
fn a_result_of_any_depth_is_refused() {
    refused(DEEPEST);
    refused(1_000_000);
}

/// A durable call's data restored from bytes is dropped without recursing when the run is dropped before it resumes.
#[test]
fn restored_durable_data_of_any_depth_drops() {
    let (waiting, started) = mpsc::channel();
    let rt = holding(0, DEEPEST, true, waiting);
    let program = rt.program("return await job()", &ProgramOptions::new());
    let state = from_bytes(&to_bytes(&suspend(program, started))).unwrap();
    let (waiting, _) = mpsc::channel();
    drop(holding(0, 0, false, waiting).resume(&state).unwrap());
}

/// Whether `call`, caught in a program run by `rt`, throws the refusal of a value past `MAX_VALUE_DEPTH_LIMIT`.
fn refuses(rt: &Runtime, call: &str) {
    let outcome = rt.execute(format!("try {{ {call} }} catch (e) {{ return String(e) }}").as_str());
    let result = outcome.result.unwrap();
    let message = result.as_string().unwrap().to_string_lossy();
    let refusal = format!(" exceeds the maximum value depth of {MAX_VALUE_DEPTH_LIMIT}.");
    assert!(message.ends_with(&refusal), "{call}: {message}");
}

/// What listing a namespace throws is the host's: the run drops it without recursing.
#[test]
fn a_namespace_listing_throws_a_value_of_any_depth() {
    let rt = Runtime::make()
        .limits(limited(MAX_VALUE_DEPTH_LIMIT))
        .globals(|_| {
            [(
                "api",
                HostValue::from(Namespace::new(
                    |_| Err(host(DEEPEST)),
                    |_| HostFunction::new(|_, _| HostValue::Undefined),
                )),
            )]
        });
    refuses(&rt, "Object.keys(api)");
}

/// A function with own properties `depth` deep.
fn with_properties(depth: usize) -> HostFunction {
    HostFunction::new(|_, _| HostValue::Undefined).properties([("p", host(depth))])
}

/// A function a call returns brings its own properties, which the program refuses past the limit: the run drops them
/// without recursing, from a sync, an async and a durable call, and with a durable function.
#[test]
fn a_returned_function_with_properties_of_any_depth_is_refused() {
    let rt = Runtime::make()
        .limits(limited(MAX_VALUE_DEPTH_LIMIT))
        .globals(|_| {
            [
                (
                    "give",
                    HostValue::from(HostFunction::new(|_, _| {
                        HostValue::from(with_properties(DEEPEST))
                    })),
                ),
                (
                    "later",
                    HostFunction::new_async(|_, _| async { Ok(with_properties(DEEPEST).into()) })
                        .into(),
                ),
                (
                    "job",
                    DurableFunction::new(
                        |_, _| async { Ok(Data::Null) },
                        |_, _| async { Ok(with_properties(DEEPEST).into()) },
                        |_, _| async {},
                    )
                    .into(),
                ),
                (
                    "durable",
                    HostFunction::new(|_, _| {
                        let f = DurableFunction::new(
                            |_, _| async { Ok(Data::Null) },
                            |_, _| async { Ok(HostValue::Undefined) },
                            |_, _| async {},
                        );
                        HostValue::from(f.properties([("p", host(DEEPEST))]))
                    })
                    .into(),
                ),
            ]
        });
    for call in ["give()", "await later()", "await job()", "durable()"] {
        refuses(&rt, call);
    }
}

/// A runtime whose `kept` returns a function beside a value past the limit, saved by its `snapshot` hooks, and whose
/// `wait` is an idempotent call that says on `started` it started and then waits, or returns at once without it.
fn keeping(started: Option<mpsc::Sender<()>>) -> Runtime {
    Runtime::make()
        .limits(limited(MAX_VALUE_DEPTH_LIMIT))
        .globals(move |_| {
            let started = started.clone();
            [
                (
                    "kept",
                    HostValue::from(
                        HostFunction::new(|_, _| {
                            let f = HostFunction::new(|_, _| HostValue::Undefined);
                            HostValue::array([f.into(), host(MAX_VALUE_DEPTH_LIMIT + 1)])
                        })
                        .snapshot(|v| Ok(v.clone()), |v| v),
                    ),
                ),
                (
                    "wait",
                    HostFunction::new_async(move |_, _| {
                        let started = started.clone();
                        async move {
                            if let Some(started) = started {
                                let _ = started.send(());
                                std::future::pending::<()>().await;
                            }
                            Ok(HostValue::Undefined)
                        }
                    })
                    .idempotent()
                    .into(),
                ),
            ]
        })
}

/// A result its owner's `snapshot` hooks would save, refused after one of its functions was made: the run keeps
/// nothing of it, so a later suspend saves the run, which resumes.
#[test]
fn a_refused_result_with_functions_leaves_a_suspend_working() {
    let (started, ready) = mpsc::channel();
    let code = "let e; try { kept() } catch (x) { e = String(x) } await wait(); return e";
    let program = keeping(Some(started)).program(code, &ProgramOptions::new());
    let state = from_bytes(&to_bytes(&suspend(program, ready))).unwrap();
    let outcome = keeping(None).resume(&state).unwrap().run().unwrap();
    let result = outcome.result.unwrap();
    let message = result.as_string().unwrap().to_string_lossy();
    let refusal = format!(" exceeds the maximum value depth of {MAX_VALUE_DEPTH_LIMIT}.");
    assert!(message.ends_with(&refusal), "{message}");
}
