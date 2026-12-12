//! Sessions (`Runtime::session`) and direct host functions (`HostFunction::direct`): Rust-only, so their expected
//! results are written here.

#![cfg(feature = "compiler")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use psychoscript::{
    Clock, Data, DiagnosticKind, HostFunction, HostValue, Json, Limits, Namespace, Outcome,
    ProgramOptions, Resolved, Runtime, Session, Val, from_bytes, to_bytes,
};
use serde_json::json;

fn ok(o: &Outcome) -> Json {
    match &o.result {
        Ok(v) => v.to_json(),
        Err(e) => panic!("expected success, got {}: {}", e.kind, e.message),
    }
}

fn failed(o: &Outcome) -> &psychoscript::Diagnostic {
    match &o.result {
        Ok(v) => panic!("expected a failure, got {v}"),
        Err(e) => e,
    }
}

fn args(items: &[Json]) -> Vec<Data> {
    items.iter().cloned().map(Data::from).collect()
}

const COUNTER: &str = r#"
let count = 0;
return {
  add(n) { count += n; return count; },
  async later(n) { await null; count += n; return { count, logged: console.log("at", count) } },
  fail() { throw new TypeError("no"); },
};
"#;

#[test]
fn a_session_keeps_its_state_from_call_to_call() {
    let rt = Runtime::make();
    let (mut s, started) = rt.session(COUNTER, &ProgramOptions::new());
    assert_eq!(ok(&started), Json::Null);
    assert_eq!(ok(&s.call("add", &args(&[json!(3)]))), json!(3));
    assert_eq!(ok(&s.call("add", &args(&[json!(4)]))), json!(7));
    let later = s.call("later", &args(&[json!(1)]));
    assert_eq!(ok(&later), json!({ "count": 8 }));
    assert_eq!(later.log_lines(), vec!["at 8"]);
    // A thrown error fails that call only, located as a run's is.
    let e = failed(&s.call("fail", &[])).clone();
    assert_eq!(e.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        e.message.to_string_lossy().starts_with("TypeError: no"),
        "{e:?}"
    );
    assert_eq!(e.location, Some((6, 18)));
    assert_eq!(ok(&s.call("add", &args(&[json!(1)]))), json!(9));
    let missing = failed(&s.call("nope", &[])).clone();
    assert!(
        missing
            .message
            .to_string_lossy()
            .contains("no function nope"),
        "{missing:?}"
    );
}

#[test]
fn a_top_level_that_fails_fails_every_call() {
    let rt = Runtime::make();
    let (mut s, started) = rt.session("throw new Error('setup')", &ProgramOptions::new());
    let first = failed(&started).message.to_string_lossy().into_owned();
    assert!(first.starts_with("Error: setup"), "{first}");
    let again = failed(&s.call("anything", &[]))
        .message
        .to_string_lossy()
        .into_owned();
    assert_eq!(again, first);
    let (mut s, started) = rt.session("return {", &ProgramOptions::new());
    assert_eq!(failed(&started).kind, DiagnosticKind::ParseError);
    assert_eq!(failed(&s.call("f", &[])).kind, DiagnosticKind::ParseError);
}

#[test]
fn each_call_gets_the_whole_timeout() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(500),
        ..Default::default()
    });
    let (mut s, started) = rt.session(
        "return { f() { let n = 0; for (let i = 0; i < 25000; i++) n++; return 1 } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(ok(&s.call("f", &[])), json!(1));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(ok(&s.call("f", &[])), json!(1));
}

#[test]
fn a_limit_a_call_passes_leaves_the_session_failed() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(100),
        ..Default::default()
    });
    let (mut s, _) = rt.session(
        "let n = 0; return { spin() { while (true) n++; }, n: () => n }",
        &ProgramOptions::new(),
    );
    assert_eq!(
        failed(&s.call("spin", &[])).kind,
        DiagnosticKind::TimeoutExceeded
    );
    assert_eq!(
        failed(&s.call("n", &[])).kind,
        DiagnosticKind::TimeoutExceeded
    );
    assert!(s.save().is_err());

    let rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(1 << 20),
        ..Default::default()
    });
    let (mut s, _) = rt.session(
        "const kept = []; return { grow() { for (;;) kept.push('x'.repeat(100) + kept.length); }, size: () => kept.length }",
        &ProgramOptions::new(),
    );
    let e = failed(&s.call("grow", &[])).clone();
    assert_eq!(e.kind, DiagnosticKind::MemoryLimitExceeded);
    let again = failed(&s.call("size", &[])).clone();
    assert_eq!(again.kind, DiagnosticKind::MemoryLimitExceeded);
    assert_eq!(again.message, e.message);
}

#[test]
fn a_call_collects_its_garbage_as_a_run_does() {
    let rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(4 << 20),
        ..Default::default()
    });
    let (mut s, started) = rt.session(
        "return { churn(n) { let last; for (let i = 0; i < n; i++) last = { i, s: 'x'.repeat(64) + i }; return last.i } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(
        ok(&s.call("churn", &args(&[json!(200_000)]))),
        json!(199_999)
    );
}

#[test]
fn a_session_collects_between_calls() {
    let rt = Runtime::make();
    let (mut s, _) = rt.session(COUNTER, &ProgramOptions::new());
    for _ in 0..20_000 {
        ok(&s.call("add", &args(&[json!(1)])));
    }
    // What its calls left behind is collected while it waits for the next, as a waiting run's is.
    let saved = to_bytes(&s.save().unwrap()).len();
    assert!(saved < 400_000, "{saved} bytes");
}

#[test]
fn async_host_functions_settle_in_a_call() {
    let rt = Runtime::make().globals(|_| {
        [(
            "later",
            HostFunction::new_async(|args, _| async move {
                Ok(HostValue::from(args[0].as_f64().unwrap_or(0.0) * 2.0))
            }),
        )]
    });
    let (mut s, started) = rt.session(
        "return { async twice(n) { return await later(n) + await later(n) }, drop() { Promise.reject(new Error('lost')); return 1 } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(ok(&s.call("twice", &args(&[json!(5)]))), json!(20));
    let dropped = s.call("drop", &[]);
    assert_eq!(ok(&dropped), json!(1));
    assert_eq!(dropped.warnings.len(), 1);
    assert!(
        dropped.warnings[0]
            .message
            .to_string_lossy()
            .contains("lost")
    );
}

#[test]
fn exports_and_values_with_accessors_work() {
    let rt = Runtime::make().globals(|_| {
        [(
            "readX",
            HostFunction::direct(|ctx, args| ctx.get(args.get(0), "x")),
        )]
    });
    let (mut s, started) = rt.session(
        "let calls = 0; const o = { get x() { calls++; return 41 } }; return { o, get f() { return () => readX(o) + 1 }, calls: () => calls }",
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(ok(&s.call("f", &[])), json!(42));
    assert_eq!(ok(&s.call("calls", &[])), json!(1));
}

/// A direct host function that writes `args[2]` to `args[0][args[1]]` (an index when it is a number).
fn writer() -> HostFunction {
    HostFunction::direct(|ctx, args| {
        let (o, k, v) = (args.get(0), args.get(1), args.get(2));
        match k.as_f64() {
            Some(i) => ctx.set_index(o, i as u32, v)?,
            None => {
                let k = ctx.text(k).unwrap_or_default().into_owned();
                ctx.set(o, &k, v)?
            }
        }
        Ok(Val::undefined())
    })
}

#[test]
fn a_direct_write_is_a_programs_write() {
    let rt = Runtime::make().globals(|_| [("write", writer())]);
    let run = |code: &str| ok(&rt.execute(code));
    // An own setter and an inherited one run, and stay.
    assert_eq!(
        run(
            "let seen = []; const o = { set v(x) { seen.push(x) } }; write(o, 'v', 1); write(o, 'v', 2); return [seen, Object.getOwnPropertyDescriptor(o, 'v').set !== undefined]"
        ),
        json!([[1, 2], true])
    );
    assert_eq!(
        run(
            "let seen; class A { set v(x) { seen = x } }; const a = new A(); write(a, 'v', 3); return [seen, Object.keys(a)]"
        ),
        json!([3, []])
    );
    // A frozen object and a read-only property refuse it, as the program's write would.
    let frozen =
        rt.execute("'use strict'; const o = Object.freeze({ a: 1 }); write(o, 'a', 2); return o.a");
    assert!(
        failed(&frozen)
            .message
            .to_string_lossy()
            .contains("TypeError"),
        "{frozen:?}"
    );
    let frozen_program = rt.execute("const o = Object.freeze({ a: 1 }); o.a = 2; return o.a");
    let frozen_direct =
        rt.execute("const o = Object.freeze({ a: 1 }); write(o, 'a', 2); return o.a");
    assert_eq!(
        frozen_direct
            .result
            .map(|d| d.to_json())
            .map_err(|e| e.message),
        frozen_program
            .result
            .map(|d| d.to_json())
            .map_err(|e| e.message)
    );
    let readonly_program = rt
        .execute("const o = {}; Object.defineProperty(o, 'a', { value: 1 }); o.a = 2; return o.a");
    let readonly_direct = rt.execute(
        "const o = {}; Object.defineProperty(o, 'a', { value: 1 }); write(o, 'a', 2); return o.a",
    );
    assert_eq!(
        readonly_direct
            .result
            .map(|d| d.to_json())
            .map_err(|e| e.message),
        readonly_program
            .result
            .map(|d| d.to_json())
            .map_err(|e| e.message)
    );
    // A typed array converts and stores the number; an array's length follows its elements.
    assert_eq!(
        run(
            "const t = new Uint8Array(2); write(t, 1, 257); write(t, 5, 1); return [t[1], t.length]"
        ),
        json!([1, 2])
    );
    assert_eq!(
        run("const a = [1]; write(a, 3, 4); write(a, 'length', 2); return [a.length, a[3]]"),
        json!([2, null])
    );
}

#[test]
fn direct_writes_count_against_the_heap() {
    let rt = Runtime::make()
        .globals(|_| [("write", writer())])
        .limits(Limits {
            max_heap_bytes: Some(1 << 20),
            ..Default::default()
        });
    let o =
        rt.execute("const a = []; for (let i = 0; i < 1e6; i++) write(a, i, i); return a.length");
    assert_eq!(failed(&o).kind, DiagnosticKind::MemoryLimitExceeded);
}

#[test]
fn direct_functions_read_and_make_values_in_place() {
    let rt = Runtime::make().globals(|_| {
        [
            (
                "describe",
                HostFunction::direct(|ctx, args| {
                    let o = args.get(0);
                    let mut fields = Vec::new();
                    for k in ctx.keys(o) {
                        let name = ctx.text(k).unwrap_or_default().into_owned();
                        let v = ctx.get(o, &name)?;
                        let text = match ctx.type_of(v) {
                            "string" => ctx.text(v).unwrap_or_default().into_owned(),
                            t => t.to_owned(),
                        };
                        let pair = format!("{name}={text}");
                        fields.push(ctx.string(&pair));
                    }
                    let tag = ctx.get(args.this(), "tag")?;
                    fields.push(tag);
                    Ok(ctx.array(&fields))
                }),
            ),
            (
                "fill",
                HostFunction::direct(|ctx, args| {
                    let Some(bytes) = ctx.bytes_mut(args.get(0)) else {
                        return Err(ctx.type_error("not bytes"));
                    };
                    for (i, b) in bytes.iter_mut().enumerate() {
                        *b = i as u8 + 1;
                    }
                    let sum: u32 = ctx
                        .bytes(args.get(0))
                        .unwrap_or(&[])
                        .iter()
                        .map(|b| *b as u32)
                        .sum();
                    let out = ctx.object();
                    ctx.set(out, "sum", Val::num(sum as f64))?;
                    Ok(out)
                }),
            ),
        ]
    });
    assert_eq!(
        ok(&rt.execute(
            "const h = { tag: 't', describe }; return h.describe({ b: 'x', 1: 2, a: undefined })"
        )),
        json!(["1=number", "b=x", "a=undefined", "t"])
    );
    assert_eq!(
        ok(&rt.execute("const f = new Float32Array([0]); const u = new Uint8Array(f.buffer, 1, 2); const r = fill(u); return [r.sum, Array.from(new Uint8Array(f.buffer))]")),
        json!([3, [0, 1, 2, 0]])
    );
    let e = rt.execute("fill({})");
    assert!(
        failed(&e)
            .message
            .to_string_lossy()
            .starts_with("TypeError: not bytes"),
        "{e:?}"
    );
}

#[test]
fn direct_functions_are_host_calls() {
    let slept = HostFunction::direct(|_, _| {
        std::thread::sleep(Duration::from_millis(200));
        Ok(Val::undefined())
    });
    let calls_back = HostFunction::direct(|ctx, args| ctx.call(args.get(0), Val::undefined(), &[]));
    let rt = Runtime::make()
        .globals(move |_| [("slept", slept.clone()), ("callsBack", calls_back.clone())])
        .limits(Limits {
            slice_ms: Some(150),
            ..Default::default()
        });
    // The host's time is not the program's; the program's time in a call the host makes is.
    assert_eq!(
        ok(&rt
            .execute("slept(); slept(); let n = 0; for (let i = 0; i < 25000; i++) n++; return 1")),
        json!(1)
    );
    let spin = rt.execute("callsBack(() => { for (;;) {} })");
    assert_eq!(failed(&spin).kind, DiagnosticKind::SliceExceeded);
    // A host function and the program calling each other run out of stack as a program does.
    let deep = rt
        .execute("function f() { return callsBack(f) } try { f() } catch (e) { return String(e) }");
    assert_eq!(
        ok(&deep),
        json!("RangeError: Maximum call stack size exceeded")
    );
}

#[test]
fn a_direct_call_refuses_a_suspend_while_it_runs() {
    let entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate = entered.clone();
    let rt = Runtime::make().globals(move |_| {
        let gate = gate.clone();
        [(
            "busy",
            HostFunction::direct(move |_, _| {
                let (m, c) = &*gate;
                *m.lock().unwrap() = true;
                c.notify_all();
                std::thread::sleep(Duration::from_millis(100));
                Ok(Val::num(1.0))
            }),
        )]
    });
    let program = rt.program("return busy()", &ProgramOptions::new());
    let suspender = program.suspender();
    std::thread::scope(|scope| {
        let run = scope.spawn(move || program.run_resumable());
        let (m, c) = &*entered;
        let mut on = m.lock().unwrap();
        while !*on {
            on = c.wait(on).unwrap();
        }
        drop(on);
        let refused = suspender.suspend(None).unwrap_err();
        assert_eq!(refused.running.len(), 1);
        assert_eq!(refused.running[0].path, "busy");
        assert!(run.join().unwrap().is_ok());
    });
}

#[test]
fn direct_functions_work_in_a_namespace() {
    let ns = Namespace::new(
        |_| Ok(vec!["sum".into()]),
        |path| match path {
            [name] if name.to_string_lossy() == "sum" => {
                Resolved::Function(HostFunction::direct(|ctx, args| {
                    let a = ctx.get_index(args.get(0), 0)?.as_f64().unwrap_or(0.0);
                    let b = ctx.get_index(args.get(0), 1)?.as_f64().unwrap_or(0.0);
                    Ok(Val::num(a + b))
                }))
            }
            _ => Resolved::Missing(psychoscript::Failure::missing("no such function")),
        },
    );
    let rt = Runtime::make().globals(move |_| [("math", ns.clone())]);
    assert_eq!(ok(&rt.execute("return math.sum([2, 3])")), json!(5));
}

#[test]
fn a_session_saves_between_calls_and_continues_from_its_state() {
    let rt = Runtime::make().globals(|_| {
        [(
            "double",
            HostFunction::direct(|_, args| Ok(Val::num(args.get(0).as_f64().unwrap_or(0.0) * 2.0))),
        )]
    });
    let (mut s, _) = rt.session(COUNTER, &ProgramOptions::new());
    assert_eq!(ok(&s.call("add", &args(&[json!(2)]))), json!(2));
    let bytes = to_bytes(&s.save().unwrap());
    assert_eq!(ok(&s.call("add", &args(&[json!(100)]))), json!(102));
    let state = from_bytes(&bytes).unwrap();
    let mut again = rt.restore_session(&state).unwrap();
    assert_eq!(ok(&again.call("add", &args(&[json!(1)]))), json!(3));
    assert_eq!(
        ok(&again.call("later", &args(&[json!(1)]))),
        json!({ "count": 4 })
    );
    // A session's state is not a run's, nor a run's a session's.
    assert!(rt.resume(&state).is_err());
    let program = rt.program("for (;;) {}", &ProgramOptions::new());
    let suspender = program.suspender();
    let suspended = std::thread::scope(|scope| {
        let run = scope.spawn(move || program.run_resumable());
        let suspended = suspender.suspend(None).unwrap();
        assert!(run.join().unwrap().is_ok());
        suspended
    });
    let psychoscript::RunOutcome::Suspended(run_state) = suspended else {
        panic!("not suspended")
    };
    assert!(rt.restore_session(&run_state.state).is_err());
}

/// The state this test's session saves goes to a new process of this test binary, which restores and calls it.
#[test]
fn a_session_continues_in_another_process() {
    let rt = Runtime::make();
    if let Some(path) = std::env::var_os("PSYCHOSCRIPT_SESSION_STATE") {
        let bytes = std::fs::read(&path).unwrap();
        let mut s = rt.restore_session(&from_bytes(&bytes).unwrap()).unwrap();
        let out = s.call("add", &args(&[json!(10)]));
        std::fs::write(path, ok(&out).to_string()).unwrap();
        return;
    }
    let (mut s, _) = rt.session(COUNTER, &ProgramOptions::new());
    ok(&s.call("add", &args(&[json!(5)])));
    let path =
        std::env::temp_dir().join(format!("psychoscript-session-{}.json", std::process::id()));
    std::fs::write(&path, to_bytes(&s.save().unwrap())).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_session_continues_in_another_process",
            "--nocapture",
        ])
        .env("PSYCHOSCRIPT_SESSION_STATE", &path)
        .status()
        .unwrap();
    assert!(status.success());
    let answer = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(answer, "15");
}

#[test]
fn a_session_is_owned_and_static() {
    fn assert_owned<T: Send + 'static>() {}
    assert_owned::<Session>();

    let mut s = {
        let rt = Runtime::make();
        let (s, started) = rt.session(COUNTER, &ProgramOptions::new());
        ok(&started);
        s
    };
    assert_eq!(ok(&s.call("add", &args(&[json!(2)]))), json!(2));
    let bytes = to_bytes(&s.save().unwrap());
    let mut restored = {
        let rt = Runtime::make();
        rt.restore_session(&from_bytes(&bytes).unwrap()).unwrap()
    };
    assert_eq!(ok(&restored.call("add", &args(&[json!(3)]))), json!(5));
}

#[test]
fn export_getter_respects_thread_cpu_timeout_and_slice() {
    let rt = Runtime::make().limits(Limits {
        clock: Clock::ThreadCpu,
        timeout_ms: Some(100),
        ..Default::default()
    });
    let (mut s, started) = rt.session(
        "return { get f() { while (true) {} } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(
        failed(&s.call("f", &[])).kind,
        DiagnosticKind::TimeoutExceeded
    );

    let rt = Runtime::make().limits(Limits {
        clock: Clock::ThreadCpu,
        slice_ms: Some(100),
        ..Default::default()
    });
    let (mut s, started) = rt.session(
        "return { get f() { while (true) {} } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(
        failed(&s.call("f", &[])).kind,
        DiagnosticKind::SliceExceeded
    );
}

#[test]
fn export_getter_after_host_sleep_gets_fresh_wall_slice() {
    let rt = Runtime::make().limits(Limits {
        clock: Clock::Wall,
        slice_ms: Some(50),
        ..Default::default()
    });
    let (mut s, started) = rt.session(
        "return { a() { return 1; }, get b() { return () => 2; } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(ok(&s.call("a", &[])), json!(1));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ok(&s.call("b", &[])), json!(2));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(ok(&s.call("a", &[])), json!(1));
}

#[test]
fn export_getter_with_inner_calls_and_errors_works() {
    let rt = Runtime::make();
    let (mut s, started) = rt.session(
        r#"
        function id(x) { return x; }
        let base = 10;
        return {
            base,
            get f() {
                let sum = 0;
                for (let i = 0; i < 10000; i++) sum += id(i);
                return (x) => sum + this.base + x;
            },
            get bad() { throw new TypeError("getter boom"); },
            get notFn() { return 123; },
            ok() { return 7; },
        };
        "#,
        &ProgramOptions::new(),
    );
    ok(&started);
    assert_eq!(ok(&s.call("f", &args(&[json!(5)]))), json!(49995015));
    assert_eq!(ok(&s.call("ok", &[])), json!(7));

    let e = failed(&s.call("bad", &[])).clone();
    assert!(
        e.message
            .to_string_lossy()
            .starts_with("TypeError: getter boom"),
        "{e:?}"
    );
    let e = failed(&s.call("notFn", &[])).clone();
    assert!(
        e.message.to_string_lossy().contains("no function notFn"),
        "{e:?}"
    );
    assert_eq!(ok(&s.call("ok", &[])), json!(7));
}

#[test]
fn top_level_promise_and_async_iife_exports_are_awaited() {
    let rt = Runtime::make();

    let (mut s, started) = rt.session(
        "return Promise.resolve({ f() { return 42; } })",
        &ProgramOptions::new(),
    );
    assert_eq!(ok(&started), Json::Null);
    assert_eq!(ok(&s.call("f", &[])), json!(42));

    let (mut s, started) = rt.session(
        "return (async () => { await null; return { f(x) { return x + 40; } }; })()",
        &ProgramOptions::new(),
    );
    assert_eq!(ok(&started), Json::Null);
    assert_eq!(ok(&s.call("f", &args(&[json!(2)]))), json!(42));

    let (mut s, started) = rt.session(
        "return Promise.reject(new Error('top reject'))",
        &ProgramOptions::new(),
    );
    let msg = failed(&started).message.to_string_lossy().into_owned();
    assert!(msg.starts_with("Error: top reject"), "{msg}");
    assert_eq!(failed(&s.call("f", &[])).message.to_string_lossy(), msg);
}

#[test]
fn session_call_enforces_max_value_depth_on_args() {
    fn deep_data(n: usize) -> Data {
        let mut d = Data::Number(1.into());
        for _ in 0..n {
            d = Data::Array(vec![d]);
        }
        d
    }
    fn discard_deep(mut d: Data) {
        while let Data::Array(mut items) = d {
            match items.pop() {
                Some(inner) => d = inner,
                None => break,
            }
        }
    }

    let rt = Runtime::make().limits(Limits {
        max_value_depth: Some(32),
        ..Default::default()
    });
    let (mut s, started) = rt.session(
        "return { echo(x) { return x; }, ping() { return 1; } }",
        &ProgramOptions::new(),
    );
    ok(&started);

    // At the exact limit: succeeds.
    let at_limit = deep_data(32);
    let res = s.call("echo", &[at_limit]);
    assert!(res.result.is_ok(), "{:?}", res.result);

    // Depth 100 past limit 32: fails cleanly with TypeError and does not poison the session.
    let d100 = deep_data(100);
    let err = failed(&s.call("echo", &[d100])).clone();
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        err.message.to_string_lossy().starts_with("TypeError:"),
        "{err:?}"
    );
    assert_eq!(ok(&s.call("ping", &[])), json!(1));

    // Depth 50,000: fails cleanly without stack overflow and does not poison the session.
    let d50k = deep_data(50_000);
    let err = failed(&s.call("echo", std::slice::from_ref(&d50k))).clone();
    discard_deep(d50k);
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        err.message.to_string_lossy().starts_with("TypeError:"),
        "{err:?}"
    );
    assert_eq!(ok(&s.call("ping", &[])), json!(1));
}

#[test]
fn each_call_starts_with_a_fresh_carried_budget() {
    let rt = Runtime::make()
        .limits(Limits {
            clock: Clock::ThreadCpu,
            timeout_ms: Some(50),
            ..Default::default()
        })
        .globals(|_| {
            [(
                "spinHost",
                HostFunction::new(|_, _| {
                    let clock = psychoscript::thread_clock::ThreadClock::current();
                    let until = clock.now() + Duration::from_millis(150);
                    while clock.now() < until {
                        std::hint::spin_loop();
                    }
                    HostValue::Undefined
                }),
            )]
        });
    let (mut s, started) = rt.session(
        "return { f() { spinHost(); let n = 0; for (let i = 0; i < 100; i++) n += i; return n; } }",
        &ProgramOptions::new(),
    );
    ok(&started);
    // 4 * 150 ms = 600 ms > 10 * 50 ms backstop: each call must reset carried CPU/slice backstops.
    for _ in 0..4 {
        assert_eq!(ok(&s.call("f", &[])), json!(4950));
    }
}
