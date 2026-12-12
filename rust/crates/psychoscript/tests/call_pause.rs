//! A suspend lands at a function's entry too, so recursion without loops can be paused and resumed from bytes.

#![cfg(feature = "compiler")]

use std::future::Future;
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use psychoscript::{Limits, ProgramOptions, RunOutcome, Runtime};
use serde_json::json;

/// Runs `code` under `limits`, suspends it 20ms in from another thread, resumes it from bytes in a fresh runtime, and
/// checks it ends as a run without the suspend does. Returns how long the suspend took to land.
fn pause_and_resume(code: &str, limits: Limits) -> Duration {
    let rt = Runtime::make().limits(limits);
    let expected = rt.execute(code).result.unwrap();
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let (outcome, took) = thread::scope(|s| {
        let h = s.spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let asked = Instant::now();
            let _ = suspender.suspend(None);
            asked.elapsed()
        });
        (program.run_resumable().unwrap(), h.join().unwrap())
    });
    let RunOutcome::Suspended(s) = outcome else {
        panic!("{code}: expected a suspended run after {took:?}");
    };
    let bytes = psychoscript::to_bytes(&s.state);
    let RunOutcome::Done(o) = Runtime::make()
        .limits(limits)
        .resume_bytes(&bytes)
        .unwrap()
        .run_resumable()
        .unwrap()
    else {
        panic!("{code}: expected an ended run");
    };
    assert_eq!(o.result.unwrap(), expected, "{code}");
    took
}

const FIB: &str = "function f(n){return n<2?n:f(n-1)+f(n-2)}";

#[test]
fn recursion_without_loops_pauses_promptly_and_resumes_from_bytes() {
    let code = format!("{FIB} return f(28)");
    assert_eq!(
        Runtime::make().execute(&code).result.unwrap(),
        json!(317811)
    );
    let took = pause_and_resume(&code, Limits::default());
    assert!(took < Duration::from_millis(50), "{took:?}");
}

#[test]
fn recursion_without_loops_pauses_promptly_under_a_slice() {
    let limits = Limits {
        slice_ms: Some(60_000),
        ..Limits::default()
    };
    let took = pause_and_resume(&format!("{FIB} return f(28)"), limits);
    assert!(took < Duration::from_millis(50), "{took:?}");
}

#[test]
fn recursion_without_loops_moves_off_the_executor() {
    let code = format!("{FIB} return f(28)");
    let rt = Runtime::make();
    let mut run = Box::pin(rt.program(&code, &ProgramOptions::new()).run_async());
    let mut cx = Context::from_waker(Waker::noop());
    let start = Instant::now();
    assert!(run.as_mut().poll(&mut cx).is_pending());
    let took = start.elapsed();
    assert!(took < Duration::from_millis(50), "{took:?}");
    let outcome = loop {
        if let Poll::Ready(o) = run.as_mut().poll(&mut cx) {
            break o.unwrap();
        }
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(outcome.result.unwrap(), json!(317811));
}

#[test]
fn mutual_recursion_callbacks_and_getters_pause_and_resume() {
    for code in [
        "function a(n){return n<2?n:b(n-1)+b(n-2)} function b(n){return n<2?n:a(n-1)+a(n-2)} return a(28)",
        &format!("{FIB} return [26, 25, 27].map(f)"),
        &format!("{FIB} return [24, 21, 25, 22, 23].sort((x, y) => f(x) - f(y))"),
        "class F { constructor(n) { this.n = n } get v() { return this.n < 2 ? this.n : new F(this.n - 1).v + new F(this.n - 2).v } } return new F(25).v",
        &format!("{FIB} const o = {{ get v() {{ return f(27) }} }}; return o.v + 1"),
    ] {
        pause_and_resume(code, Limits::default());
    }
}
