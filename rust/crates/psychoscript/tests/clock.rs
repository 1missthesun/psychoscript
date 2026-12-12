//! `Limits::clock`: a timeout on the wall clock (the default) or on the CPU time of the threads running the program,
//! which a loaded machine doesn't use up, with waits on host calls counted on the wall clock against a backstop.

#![cfg(feature = "compiler")]

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use psychoscript::{
    Clock, DiagnosticKind, HostFunction, HostValue, Limits, ProgramOptions, Returned, RunOutcome,
    Runtime,
};
use serde_json::json;

/// The starvation test keeps every core busy where it can't pin its spinners (macOS): the tests that time something
/// hold this shared, and it holds it alone.
static HOG: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn quiet() -> std::sync::RwLockReadGuard<'static, ()> {
    HOG.read().unwrap_or_else(|e| e.into_inner())
}

fn limits(ms: u64, clock: Clock) -> Limits {
    Limits {
        timeout_ms: Some(ms),
        clock,
        ..Limits::default()
    }
}

fn timed_out(o: &psychoscript::Outcome) -> bool {
    matches!(&o.result, Err(d) if d.kind == DiagnosticKind::TimeoutExceeded)
}

/// Drives a future on this thread, parking while it waits.
fn drive<F: Future>(future: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(v) = future.as_mut().poll(&mut cx) {
            return v;
        }
        thread::park();
    }
}

#[test]
fn the_default_clock_is_the_wall_clock() {
    let _quiet = quiet();
    assert_eq!(Limits::default().clock, Clock::Wall);
    let o = Runtime::make()
        .limits(Limits {
            timeout_ms: Some(100),
            ..Limits::default()
        })
        .execute("while (true) {}");
    assert_eq!(
        o.result.unwrap_err().message_lossy(),
        "Execution timed out after 100ms."
    );
}

#[test]
fn a_busy_loop_is_stopped_at_its_cpu_budget() {
    let _quiet = quiet();
    let rt = Runtime::make().limits(limits(300, Clock::ThreadCpu));
    let before = psychoscript::thread_clock::ThreadClock::current().now();
    let o = rt.execute("while (true) {}");
    let used = psychoscript::thread_clock::ThreadClock::current().now() - before;
    assert_eq!(
        o.result.unwrap_err().message_lossy(),
        "Execution timed out after 300ms."
    );
    // In the round-trip test mode the thread also saves and restores the run every few milliseconds, which isn't
    // the run's time, as a resume isn't.
    let most = match roundtrip() {
        true => Duration::from_secs(3),
        false => Duration::from_millis(600),
    };
    assert!(
        used >= Duration::from_millis(300) && used < most,
        "{used:?}"
    );
}

/// Whether the round-trip test mode is on (`PSYCHOSCRIPT_ROUNDTRIP=1`).
fn roundtrip() -> bool {
    std::env::var_os("PSYCHOSCRIPT_ROUNDTRIP").is_some_and(|v| v == "1")
}

#[test]
fn a_busy_loop_on_the_run_s_worker_is_stopped_at_its_cpu_budget() {
    let _quiet = quiet();
    // Driven as a future, the loop moves to the run's worker thread after a millisecond: its CPU time counts there.
    let rt = Runtime::make().limits(limits(200, Clock::ThreadCpu));
    let start = Instant::now();
    let o = drive(rt.execute_async("while (true) {}", &ProgramOptions::new())).unwrap();
    assert!(timed_out(&o));
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(200) && took < Duration::from_secs(5),
        "{took:?}"
    );
}

#[test]
fn waiting_on_host_calls_is_not_cpu_time() {
    let _quiet = quiet();
    // Ten 30 ms waits: 300 ms on the wall clock, which a 100 ms wall-clock timeout doesn't allow.
    let rt = |clock| {
        Runtime::make().limits(limits(100, clock)).globals(|_| {
            [(
                "nap",
                HostFunction::new_async(|_, _| async {
                    thread::sleep(Duration::from_millis(30));
                    Ok(HostValue::Number(1.0))
                }),
            )]
        })
    };
    let code = "let n = 0; for (let i = 0; i < 10; i++) n += await nap(); return n";
    assert_eq!(
        rt(Clock::ThreadCpu).execute(code).result.unwrap(),
        json!(10)
    );
    assert!(timed_out(&rt(Clock::Wall).execute(code)));
}

#[test]
fn a_wait_that_never_ends_ends_at_the_wall_clock_backstop() {
    let _quiet = quiet();
    // Ten times the 50 ms timeout, on the wall clock: an async call, and a call the program blocks on.
    for (code, f) in [
        (
            "await never()",
            HostFunction::new_async(|_, _| std::future::pending()),
        ),
        (
            "never()",
            HostFunction::new(|_, _| Returned::Block(Box::pin(std::future::pending()))),
        ),
    ] {
        let rt = Runtime::make()
            .limits(limits(50, Clock::ThreadCpu))
            .globals(move |_| [("never", HostValue::from(f.clone()))]);
        let start = Instant::now();
        assert!(timed_out(&rt.execute(code)), "{code}");
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(450) && took < Duration::from_secs(5),
            "{code}: {took:?}"
        );
    }
}

fn sliced(ms: u64, clock: Clock) -> Limits {
    Limits {
        slice_ms: Some(ms),
        clock,
        ..Limits::default()
    }
}

fn sliced_out(o: &psychoscript::Outcome) -> bool {
    matches!(&o.result, Err(d) if d.kind == DiagnosticKind::SliceExceeded)
}

/// A runtime whose `tick()` is an async host call that settles at once; `nap(ms)` a synchronous one that sleeps,
/// `burn(ms)` one that spins, `spend(ms)` one that spins until it has used that much CPU time, and `block(ms)` one that
/// the program blocks on while it sleeps.
fn ticking(limits: Limits) -> Runtime {
    let ms = |args: &[HostValue]| args.first().and_then(HostValue::as_f64).unwrap_or(0.0) as u64;
    Runtime::make().limits(limits).globals(move |_| {
        [
            (
                "tick",
                HostFunction::new_async(|_, _| async { Ok(HostValue::Number(1.0)) }),
            ),
            (
                "nap",
                HostFunction::new(move |args, _| {
                    thread::sleep(Duration::from_millis(ms(&args)));
                    HostValue::Undefined
                }),
            ),
            (
                "burn",
                HostFunction::new(move |args, _| {
                    let until = Instant::now() + Duration::from_millis(ms(&args));
                    while Instant::now() < until {
                        std::hint::spin_loop();
                    }
                    HostValue::Undefined
                }),
            ),
            (
                "spend",
                HostFunction::new(move |args, _| {
                    let clock = psychoscript::thread_clock::ThreadClock::current();
                    let until = clock.now() + Duration::from_millis(ms(&args));
                    while clock.now() < until {
                        std::hint::spin_loop();
                    }
                    HostValue::Undefined
                }),
            ),
            (
                "block",
                HostFunction::new(move |args, _| {
                    let ms = ms(&args);
                    Returned::Block(Box::pin(async move {
                        thread::sleep(Duration::from_millis(ms));
                        Ok(HostValue::Undefined)
                    }))
                }),
            ),
        ]
    })
}

#[test]
fn a_loop_that_never_awaits_stops_at_the_slice() {
    let _quiet = quiet();
    for clock in [Clock::Wall, Clock::ThreadCpu] {
        let start = Instant::now();
        let o = ticking(sliced(50, clock)).execute("await tick(); while (true) {}");
        let took = start.elapsed();
        assert!(sliced_out(&o), "{clock:?}: {:?}", o.result);
        assert_eq!(
            o.result.unwrap_err().message_lossy(),
            "The program ran longer than 50ms without awaiting."
        );
        assert!(
            took >= Duration::from_millis(50) && took < Duration::from_secs(2),
            "{clock:?}: {took:?}"
        );
    }
    // Promise jobs don't wait on the host: a loop of them is one stretch.
    let o = ticking(sliced(50, Clock::Wall)).execute("while (true) await null");
    assert!(sliced_out(&o), "{:?}", o.result);
}

/// The String methods that walk a global pattern's matches in Rust, away from the interpreter's own safe points: the
/// code and expected length of a run over 200,000 matches, and the code a timed run uses. The timed runs pass a
/// million matches, so they spend their budget in the built-in's loop rather than in building the string; `matchAll`
/// collects every match before it returns, so one `next()` runs that loop too.
const GLOBAL_LOOPS: [(&str, &str, usize, &str); 4] = [
    (
        "match",
        "return text.match(/a/g).length",
        200_000,
        "return text.match(/a/g).length",
    ),
    (
        "matchAll",
        "return [...text.matchAll(/a/g)].length",
        200_000,
        "return text.matchAll(/a/g).next().done",
    ),
    (
        "replace",
        "return text.replace(/a/g, \"b\").length",
        200_000,
        "return text.replace(/a/g, \"b\").length",
    ),
    (
        "split",
        "return text.split(/a/).length",
        200_001,
        "return text.split(/a/).length",
    ),
];

/// A run whose `text` is `n` a's.
fn with_text(n: usize) -> ProgramOptions {
    ProgramOptions::new().bindings([("text", json!("a".repeat(n)))])
}

#[test]
fn a_long_global_match_loop_stops_at_the_timeout() {
    let _quiet = quiet();
    for (what, output_code, len, timed_code) in GLOBAL_LOOPS {
        let o = Runtime::make().execute_with(output_code, &with_text(200_000));
        assert_eq!(o.result.unwrap(), json!(len), "{what}");
        let start = Instant::now();
        let o = Runtime::make()
            .limits(limits(5, Clock::Wall))
            .execute_with(timed_code, &with_text(1_000_000));
        let took = start.elapsed();
        assert!(timed_out(&o), "{what}: {:?} after {took:?}", o.result);
        assert!(took < Duration::from_secs(2), "{what}: {took:?}");
    }
}

#[test]
fn a_long_global_match_loop_stops_at_the_slice() {
    let _quiet = quiet();
    for (what, _, _, code) in GLOBAL_LOOPS {
        let start = Instant::now();
        let o = Runtime::make()
            .limits(sliced(5, Clock::Wall))
            .execute_with(code, &with_text(1_000_000));
        let took = start.elapsed();
        assert!(sliced_out(&o), "{what}: {:?} after {took:?}", o.result);
        assert_eq!(
            o.result.unwrap_err().message_lossy(),
            "The program ran longer than 5ms without awaiting.",
            "{what}"
        );
        assert!(took < Duration::from_secs(2), "{what}: {took:?}");
    }
}

#[test]
fn a_huge_join_stops_at_its_timeout() {
    let _quiet = quiet();
    // A sparse array of five million holes: joining it walks every one in Rust.
    let code = "return new Array(5_000_000).join(\",\").length";
    let o = Runtime::make().execute(code);
    assert_eq!(o.result.unwrap(), json!(4_999_999));
    let start = Instant::now();
    let o = Runtime::make().limits(limits(5, Clock::Wall)).execute(code);
    let took = start.elapsed();
    assert!(timed_out(&o), "{:?} after {took:?}", o.result);
    assert!(took < Duration::from_secs(2), "{took:?}");
}

#[test]
fn a_program_that_awaits_the_host_often_runs_past_the_slice() {
    let _quiet = quiet();
    // Fifty stretches of 10 ms, half a second in all, under a 50 ms slice.
    let code = "for (let i = 0; i < 50; i++) { const t = Date.now(); while (Date.now() - t < 10) {} await tick() } return 1";
    for clock in [Clock::Wall, Clock::ThreadCpu] {
        let start = Instant::now();
        let o = ticking(sliced(50, clock)).execute(code);
        assert_eq!(o.result.unwrap(), json!(1), "{clock:?}");
        assert!(start.elapsed() >= Duration::from_millis(400));
    }
}

#[test]
fn host_calls_are_not_counted_in_the_cpu_time() {
    let _quiet = quiet();
    // 400 ms of CPU time in host calls, then a loop that never ends, under a 200 ms timeout: the run stops once the
    // loop alone has used 200 ms.
    let clock = psychoscript::thread_clock::ThreadClock::current();
    let before = clock.now();
    let o =
        ticking(limits(200, Clock::ThreadCpu)).execute("spend(200); spend(200); while (true) {}");
    let used = clock.now() - before;
    assert!(timed_out(&o), "{:?}", o.result);
    assert!(
        used >= Duration::from_millis(600) && used < Duration::from_millis(1000),
        "{used:?}"
    );
    // Without the loop, it completes.
    let o = ticking(limits(200, Clock::ThreadCpu)).execute("spend(200); spend(200); return 1");
    assert_eq!(o.result.unwrap(), json!(1));
}

#[test]
fn a_host_call_off_the_cpu_is_left_out_in_full_and_the_run_still_ends() {
    let _quiet = quiet();
    let clock = psychoscript::thread_clock::ThreadClock::current();
    // 150 ms of the program's own CPU time, then a host call that sleeps for 500 ms, then a loop that never ends,
    // under a 200 ms timeout. The host call is left out by its wall time, which can take the program's CPU time in
    // the same interval between readings with it, so the run stops late, never early.
    let before = clock.now();
    let o = ticking(limits(200, Clock::ThreadCpu))
        .execute("const t = Date.now(); while (Date.now() - t < 150) {} nap(500); while (true) {}");
    let used = clock.now() - before;
    assert!(timed_out(&o), "{:?}", o.result);
    assert!(
        used >= Duration::from_millis(200) && used < Duration::from_millis(600),
        "{used:?}"
    );
    // Program work and sleeping host calls in turn, under a 30 ms timeout or slice: the host calls' wall time covers
    // the CPU time of each interval, so the program counts next to nothing. The thread's CPU time with host calls
    // still ends the run, at ten times the budget.
    let code = "while (true) { const t = Date.now(); while (Date.now() - t < 1) {} nap(1) }";
    let ends = |limits: Limits, over: fn(&psychoscript::Outcome) -> bool| {
        let before = clock.now();
        let o = ticking(limits).execute(code);
        let used = clock.now() - before;
        assert!(over(&o), "{:?}", o.result);
        assert!(
            used >= Duration::from_millis(30) && used < Duration::from_millis(600),
            "{used:?}"
        );
    };
    ends(limits(30, Clock::ThreadCpu), timed_out);
    ends(sliced(30, Clock::ThreadCpu), sliced_out);
}

#[test]
fn host_calls_are_not_counted_in_the_slice() {
    let _quiet = quiet();
    // 300 ms in host calls without awaiting, under a 50 ms slice: sleeping, spinning and blocking.
    for (clock, code) in [
        (Clock::Wall, "nap(100); nap(100); nap(100); return 1"),
        (
            Clock::ThreadCpu,
            "burn(100); burn(100); burn(100); return 1",
        ),
        (Clock::Wall, "burn(100); burn(100); burn(100); return 1"),
        (Clock::Wall, "block(100); block(100); block(100); return 1"),
    ] {
        let o = ticking(sliced(50, clock)).execute(code);
        assert_eq!(o.result.unwrap(), json!(1), "{clock:?}: {code}");
    }
}

/// Runs `code` on another thread and suspends it once it waits on a host call: the saved state.
fn suspend_waiting(rt: &Runtime, code: &str) -> psychoscript::Snapshot {
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    thread::scope(|s| {
        let running = s.spawn(move || program.run_resumable().unwrap());
        let state = loop {
            match suspender.suspend(None) {
                Ok(RunOutcome::Suspended(s)) => break s.state,
                Ok(RunOutcome::Done(o)) => panic!("the run ended: {:?}", o.result),
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        };
        running.join().unwrap();
        state
    })
}

/// A runtime whose `wait` never settles, an idempotent call a run can be suspended in.
fn waiting(limits: Limits) -> Runtime {
    Runtime::make().limits(limits).globals(|_| {
        [(
            "wait",
            HostValue::from(HostFunction::new_async(|_, _| std::future::pending()).idempotent()),
        )]
    })
}

#[test]
fn a_suspended_run_keeps_its_clock() {
    let _quiet = quiet();
    let code = "let n = 0; for (let i = 0; i < 1000; i++) n += i; await wait(); return n";
    let state = suspend_waiting(&waiting(limits(50, Clock::ThreadCpu)), code);
    assert_eq!(state.0["header"]["limits"]["clock"], json!("threadCpu"));
    let slice = suspend_waiting(
        &waiting(Limits {
            slice_ms: Some(50),
            ..limits(1000, Clock::ThreadCpu)
        }),
        code,
    );
    assert_eq!(slice.0["header"]["limits"]["sliceMs"], json!(50));
    // A runtime without limits resumes it with its own: the wait ends at the backstop, ten times the timeout.
    let start = Instant::now();
    let o = waiting(Limits::default())
        .resume(&state)
        .unwrap()
        .run()
        .unwrap();
    assert!(timed_out(&o));
    assert!(
        start.elapsed() >= Duration::from_millis(450),
        "{:?}",
        start.elapsed()
    );
    // A wall-clock run's header is as it was.
    let state = suspend_waiting(&waiting(limits(50, Clock::Wall)), "await wait()");
    assert_eq!(
        state.0["header"]["limits"],
        json!({ "timeoutMs": 50, "maxOutputBytes": null })
    );
}

/// Runs `code`, suspending it about every 40 ms and resuming it from its state's bytes until it ends: its outcome, how
/// many times it resumed, and the wall-clock time it was running.
fn resumed_every_40ms(rt: &Runtime, code: &str) -> (psychoscript::Outcome, u32, Duration) {
    let mut program = rt.program(code, &ProgramOptions::new());
    let mut running_for = Duration::ZERO;
    for resumes in 0.. {
        let suspender = program.suspender();
        let start = Instant::now();
        let outcome = thread::scope(|s| {
            let running = s.spawn(move || program.run_resumable().unwrap());
            thread::sleep(Duration::from_millis(40));
            while !running.is_finished() && suspender.suspend(None).is_err() {
                thread::sleep(Duration::from_millis(1));
            }
            running.join().unwrap()
        });
        running_for += start.elapsed();
        match outcome {
            RunOutcome::Done(o) => return (o, resumes, running_for),
            RunOutcome::Suspended(s) => {
                let bytes = psychoscript::to_bytes(&s.state);
                program = rt.resume_bytes(&bytes).unwrap();
            }
        }
    }
    unreachable!()
}

#[test]
fn a_run_resumed_again_and_again_keeps_its_slice_its_timeout_and_its_waits() {
    let _quiet = quiet();
    // Resumed every 40 ms, a run ends once it has run `ms` in all.
    let ends =
        |rt: Runtime, code: &str, ms: u64, over: fn(&psychoscript::Outcome) -> bool, what: &str| {
            let budget = Duration::from_millis(ms);
            let (o, resumes, running_for) = resumed_every_40ms(&rt, code);
            assert!(over(&o), "{what}: {:?} after {resumes} resumes", o.result);
            assert!(
                resumes >= 1
                    && running_for >= budget
                    && running_for < budget + Duration::from_secs(3),
                "{what}: {resumes} resumes, {running_for:?}"
            );
        };
    let busy = "await tick(); while (true) {}";
    for clock in [Clock::Wall, Clock::ThreadCpu] {
        let slice = format!("{clock:?} slice");
        ends(ticking(sliced(300, clock)), busy, 300, sliced_out, &slice);
        let timeout = format!("{clock:?} timeout");
        ends(ticking(limits(300, clock)), busy, 300, timed_out, &timeout);
    }
    // A stretch's CPU time isn't measured before it has run a sixteenth of the slice, here 200 ms, longer than the run
    // goes between resumes: each resume measures it from there on.
    let slow = ticking(sliced(3200, Clock::ThreadCpu));
    ends(
        slow,
        busy,
        3200,
        sliced_out,
        "ThreadCpu slice past its slack",
    );
    // Waits under a 30 ms CPU timeout end the run at the backstop, ten times it.
    ends(
        waiting(limits(30, Clock::ThreadCpu)),
        "await wait()",
        300,
        timed_out,
        "waits",
    );
}

#[test]
fn a_resumed_run_keeps_its_cpu_time_with_host_calls() {
    let _quiet = quiet();
    // `spend(ms)` uses that much CPU time in a host call; `wait()` never settles the first time, and at once after.
    let ms = |args: &[HostValue]| args.first().and_then(HostValue::as_f64).unwrap_or(0.0) as u64;
    let waited = Arc::new(AtomicBool::new(false));
    let rt = Runtime::make()
        .limits(limits(30, Clock::ThreadCpu))
        .globals(move |_| {
            let waited = waited.clone();
            [
                (
                    "spend",
                    HostValue::from(HostFunction::new(move |args, _| {
                        let clock = psychoscript::thread_clock::ThreadClock::current();
                        let until = clock.now() + Duration::from_millis(ms(&args));
                        while clock.now() < until {
                            std::hint::spin_loop();
                        }
                        HostValue::Undefined
                    })),
                ),
                (
                    "wait",
                    HostValue::from(
                        HostFunction::new_async(move |_, _| {
                            let again = waited.swap(true, Ordering::Relaxed);
                            async move {
                                if !again {
                                    std::future::pending::<()>().await;
                                }
                                Ok(HostValue::Undefined)
                            }
                        })
                        .idempotent(),
                    ),
                ),
            ]
        });
    // 200 ms of CPU time in host calls before the suspend and 200 ms after, under a 30 ms timeout: past the backstop,
    // ten times it, in all.
    let code = "spend(200); await wait(); spend(200); await wait(); return 1";
    let state = suspend_waiting(&rt, code);
    assert!(state.0["header"]["budget"]["totalUs"].as_u64().unwrap() >= 200_000);
    let o = rt.resume(&state).unwrap().run().unwrap();
    assert!(timed_out(&o), "{:?}", o.result);
}

/// A future that stays pending for `duration` and wakes its task from another thread.
fn after(duration: Duration) -> impl Future<Output = ()> + Send + 'static {
    struct Timer {
        state: Arc<std::sync::Mutex<(bool, Option<Waker>)>>,
    }
    impl Future for Timer {
        type Output = ();
        fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.0 {
                Poll::Ready(())
            } else {
                g.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
    let state = Arc::new(std::sync::Mutex::new((false, None::<Waker>)));
    let wakeup = state.clone();
    thread::spawn(move || {
        thread::sleep(duration);
        let waker = {
            let mut g = wakeup.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = true;
            g.1.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    });
    Timer { state }
}

#[test]
fn wall_slice_excludes_async_host_waits() {
    let _quiet = quiet();
    let rt = Runtime::make()
        .limits(sliced(50, Clock::Wall))
        .globals(|_| {
            [
                (
                    "slow",
                    HostFunction::new_async(|_, _| async {
                        after(Duration::from_millis(120)).await;
                        Ok(HostValue::Number(42.0))
                    }),
                ),
                (
                    "slow_poll",
                    HostFunction::new_async(|_, _| async {
                        thread::sleep(Duration::from_millis(120));
                        Ok(HostValue::Number(7.0))
                    }),
                ),
            ]
        });
    for code in ["return await slow()", "return await slow_poll()"] {
        let expected = if code.contains("slow_poll") { 7 } else { 42 };
        let o = rt.program(code, &ProgramOptions::new()).run().unwrap();
        assert_eq!(o.result.unwrap(), json!(expected), "run: {code}");
        let o = drive(rt.program(code, &ProgramOptions::new()).run_async()).unwrap();
        assert_eq!(o.result.unwrap(), json!(expected), "run_async: {code}");
    }
}

#[test]
fn wall_slice_excludes_async_host_waits_across_suspend_and_resume() {
    let _quiet = quiet();
    // 30 ms async wait -> suspend -> bytes -> resume -> 30 ms async wait, under a 50 ms wall slice.
    let attempt = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let rt = Runtime::make()
        .limits(sliced(50, Clock::Wall))
        .globals(move |_| {
            let attempt = attempt.clone();
            [(
                "slow",
                HostValue::from(
                    HostFunction::new_async(move |_, _| {
                        let n = attempt.fetch_add(1, Ordering::Relaxed);
                        async move {
                            let ms = if n == 0 { 100 } else { 30 };
                            after(Duration::from_millis(ms)).await;
                            Ok(HostValue::Number(1.0))
                        }
                    })
                    .idempotent(),
                ),
            )]
        });
    let program = rt.program("return await slow()", &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = thread::scope(|s| {
        let running = s.spawn(move || program.run_resumable().unwrap());
        thread::sleep(Duration::from_millis(30));
        let _ = suspender.suspend(None);
        running.join().unwrap()
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("expected Suspended, got {outcome:?}");
    };
    assert_eq!(suspended.state.0["header"]["budget"]["stretchUs"], json!(0));
    let bytes = psychoscript::to_bytes(&suspended.state);
    let resumed = rt.resume_bytes(&bytes).unwrap();
    let _keep = resumed.suspender();
    let resumed = resumed.run().unwrap();
    assert_eq!(resumed.result.unwrap(), json!(1));

    // 80 ms async wait (> 50 ms wall slice) -> suspend() must suspend cleanly instead of SliceExceeded.
    let wait_rt = waiting(sliced(50, Clock::Wall));
    let program = wait_rt.program("return await wait()", &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = thread::scope(|s| {
        let running = s.spawn(move || program.run_resumable().unwrap());
        thread::sleep(Duration::from_millis(80));
        let reply = suspender.suspend(None).unwrap();
        let joined = running.join().unwrap();
        assert!(matches!(reply, RunOutcome::Suspended(_)), "{reply:?}");
        joined
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("expected Suspended after 80ms wait, got {outcome:?}");
    };
    assert_eq!(suspended.state.0["header"]["budget"]["stretchUs"], json!(0));
}

#[test]
fn thread_cpu_slice_accumulates_across_sub_ms_resumes() {
    let _quiet = quiet();
    let rt = Runtime::make().limits(sliced(50, Clock::ThreadCpu));
    let mut program = rt.program("while (true) {}", &ProgramOptions::new());
    let mut sub_ms_seen = false;
    let mut last_stretch_total_us = 0u64;
    let mut done = None;
    for resumes in 0..300u32 {
        let suspender = program.suspender();
        let outcome = thread::scope(|s| {
            let running = s.spawn(move || program.run_resumable().unwrap());
            let until = Instant::now() + Duration::from_micros(400);
            while !running.is_finished() && Instant::now() < until {
                std::hint::spin_loop();
            }
            while !running.is_finished() && suspender.suspend(None).is_err() {
                std::hint::spin_loop();
            }
            running.join().unwrap()
        });
        match outcome {
            RunOutcome::Done(o) => {
                done = Some((o, resumes));
                break;
            }
            RunOutcome::Suspended(s) => {
                let budget = &s.state.0["header"]["budget"];
                let active_ms = budget["activeMs"].as_u64().unwrap();
                let active_us = budget["activeUs"].as_u64().unwrap();
                let stretch_us = budget["stretchUs"].as_u64().unwrap();
                last_stretch_total_us = budget["stretchTotalUs"].as_u64().unwrap();
                assert_eq!(active_ms, active_us / 1000);
                assert!(
                    active_us >= stretch_us,
                    "activeUs ({active_us}) < stretchUs ({stretch_us}) at resume {resumes}"
                );
                if active_us % 1000 != 0 {
                    sub_ms_seen = true;
                }
                let bytes = psychoscript::to_bytes(&s.state);
                program = rt.resume_bytes(&bytes).unwrap();
            }
        }
    }
    let (o, resumes) = done.expect("loop ran 300 resumes without hitting SliceExceeded");
    assert!(sliced_out(&o), "{:?} after {resumes} resumes", o.result);
    assert!(
        sub_ms_seen,
        "expected microsecond activeUs precision across {resumes} resumes"
    );
    assert!(
        last_stretch_total_us < 100_000,
        "stretchTotalUs grew too far before SliceExceeded: {last_stretch_total_us}us ({resumes} resumes)"
    );
}

/// The thread's CPU, and pinning to it, on Linux.
#[cfg(target_os = "linux")]
mod pin {
    /// The first CPU the calling thread may run on.
    pub fn first_cpu() -> Option<usize> {
        // SAFETY: a plain C bit set, for which all zeroes is empty; `set` is a valid out pointer of its size.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) } != 0 {
            return None;
        }
        // SAFETY: `set` is initialized, and the index within its size.
        (0..libc::CPU_SETSIZE as usize).find(|&c| unsafe { libc::CPU_ISSET(c, &set) })
    }

    /// Pins the calling thread to `cpu`; false when the OS refuses.
    pub fn to(cpu: usize) -> bool {
        // SAFETY: as above; `set` holds `cpu` only, and is passed with its size.
        let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        unsafe { libc::CPU_SET(cpu, &mut set) };
        unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set) == 0 }
    }
}

/// Where this thread runs, and the threads that will keep that CPU busy: on Linux the thread and sixteen spinners
/// pinned to one CPU; elsewhere (macOS has no pinning) sixteen spinners for every core.
#[cfg(target_os = "linux")]
fn starve() -> Option<(usize, fn())> {
    static CPU: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let cpu = pin::first_cpu().filter(|&c| pin::to(c))?;
    CPU.set(cpu).ok();
    Some((16, || {
        pin::to(*CPU.get().unwrap());
    }))
}

#[cfg(not(target_os = "linux"))]
fn starve() -> Option<(usize, fn())> {
    let cores = thread::available_parallelism().map_or(8, |n| n.get());
    Some((16 * cores, || {}))
}

#[test]
fn a_run_starved_by_a_cpu_hog_is_not_timed_out() {
    let _hog = HOG.write().unwrap_or_else(|e| e.into_inner());
    thread::spawn(|| {
        let Some((spinners, place)) = starve() else {
            eprintln!("skipped: this thread can't be pinned to a CPU");
            return;
        };
        // A loop of about 80 ms of CPU time, measured on this thread before the hog starts.
        let program = |n: u64| {
            format!("let s = 0; for (let i = 0; i < {n}; i++) s = (s + i * 7) % 1000003; return s")
        };
        let probe = 200_000u64;
        let clock = psychoscript::thread_clock::ThreadClock::current();
        let before = clock.now();
        Runtime::make().execute(&program(probe)).result.unwrap();
        let per = (clock.now() - before).as_secs_f64() / probe as f64;
        let n = ((0.08 / per) as u64).max(1000);
        let code = program(n);
        // Two stretches of half that, awaiting the host in between. The first calls the host when its CPU time is
        // measured, after an eighth, and the call spends 70 ms of CPU time.
        let part = |k: u64| format!("for (let i = 0; i < {k}; i++) s = (s + i * 7) % 1000003;");
        let stretches = format!(
            "let s = 0; {} spend(70); {} await tick(); {} return s",
            part(n / 8),
            part(n * 3 / 8),
            part(n / 2)
        );
        // The spinners, for a few seconds at most.
        let stop = Arc::new(AtomicBool::new(false));
        let hogs: Vec<_> = (0..spinners)
            .map(|_| {
                let stop = stop.clone();
                thread::spawn(move || {
                    place();
                    let until = Instant::now() + Duration::from_secs(8);
                    while !stop.load(Ordering::Relaxed) && Instant::now() < until {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(20));
        // The wall clock runs out on this thread's share of the CPU; its CPU time doesn't. A run reads its clock
        // every 20,000 steps, and where a step is slow (the collector's stress mode, on a busy machine) 80 ms are
        // fewer than that: so the run that is to time out is three readings long at least.
        let wall = Runtime::make()
            .limits(limits(400, Clock::Wall))
            .execute(&program(n.max(60_000)));
        let start = Instant::now();
        let cpu_run = Runtime::make()
            .limits(limits(400, Clock::ThreadCpu))
            .execute(&code);
        let took = start.elapsed();
        // The same for a 100 ms slice: each stretch's wall time is over it, its own CPU time isn't, and with the host
        // call's it would be. The host call, waiting for the CPU most of the time, is left out in full; so it is under
        // a 120 ms timeout, which the program's 80 ms are under and 150 ms with the host call's aren't.
        let wall_slice = ticking(sliced(100, Clock::Wall)).execute(&stretches);
        let cpu_slice = ticking(Limits {
            timeout_ms: Some(120),
            ..sliced(100, Clock::ThreadCpu)
        })
        .execute(&stretches);
        stop.store(true, Ordering::Relaxed);
        for h in hogs {
            h.join().unwrap();
        }
        assert!(
            cpu_run.result.is_ok(),
            "{:?} after {took:?}",
            cpu_run.result
        );
        assert!(
            timed_out(&wall),
            "the hog didn't starve the run: {:?}",
            wall.result
        );
        assert!(cpu_slice.result.is_ok(), "{:?}", cpu_slice.result);
        assert!(
            sliced_out(&wall_slice),
            "the hog didn't starve the run: {:?}",
            wall_slice.result
        );
        eprintln!(
            "{spinners} spinners: a run of {n} iterations, about 80 ms of CPU time, took {took:?}"
        );
    })
    .join()
    .unwrap();
}
