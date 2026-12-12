//! Cooperative polling of synchronous `Returned::Block` host futures on single-threaded executors:
//! pre-offload, post-offload, `Runtime::offload(false)`, error/interrupt/timeout/drop handling,
//! `Suspender` refusal, `Clock::Wall`/`Clock::ThreadCpu` `slice_ms`, and `TypedArray` zero-copy lends.

#![cfg(feature = "compiler")]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use psychoscript::{
    Clock, Data, DiagnosticKind, HostError, HostFunction, HostString, HostValue, Limits, Namespace,
    ProgramOptions, Returned, RunOutcome, Runtime, SuspendError, TypedArray,
};
use serde_json::json;

/// A single-threaded cooperative timer executor (equivalent to Tokio's `current_thread` runtime):
/// timers ONLY fire inside `block_on` after the driven future returns `Poll::Pending`. If anything
/// parks the executor thread synchronously while waiting for a `CoopTimer`, that timer can never
/// wake it.
type TimerList = Vec<(Instant, Option<Waker>)>;

#[derive(Clone, Default)]
struct CoopTimers {
    inner: Arc<Mutex<TimerList>>,
}

impl CoopTimers {
    fn sleep(&self, dur: Duration) -> CoopSleep {
        CoopSleep {
            timers: self.clone(),
            at: Instant::now() + dur,
            slot: None,
        }
    }

    fn fire_due(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut to_wake = Vec::new();
        let mut next: Option<Instant> = None;
        {
            let mut list = self.inner.lock().unwrap();
            let mut i = 0;
            while i < list.len() {
                if list[i].0 <= now {
                    if let Some(w) = list.swap_remove(i).1 {
                        to_wake.push(w);
                    }
                } else {
                    next = Some(match next {
                        Some(cur) => cur.min(list[i].0),
                        None => list[i].0,
                    });
                    i += 1;
                }
            }
        }
        for w in to_wake {
            w.wake();
        }
        next
    }

    /// Drives `future` cooperatively on the calling thread, advancing cooperative timers only when
    /// `future` returns `Poll::Pending`. Panics if `future` does not finish within `budget`.
    fn drive<F: Future>(&self, future: F, budget: Duration) -> F::Output {
        struct Flag {
            woken: Mutex<bool>,
            cv: Condvar,
        }
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                *self.woken.lock().unwrap() = true;
                self.cv.notify_one();
            }
        }
        let deadline = Instant::now() + budget;
        let flag = Arc::new(Flag {
            woken: Mutex::new(false),
            cv: Condvar::new(),
        });
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            if let Poll::Ready(v) = future.as_mut().poll(&mut cx) {
                return v;
            }
            let next_timer = self.fire_due();
            let now = Instant::now();
            assert!(
                now < deadline,
                "CoopTimers::drive exceeded budget ({budget:?}) — likely deadlocked"
            );
            let mut woken = flag.woken.lock().unwrap();
            if !*woken {
                let until = match next_timer {
                    Some(t) => t.min(deadline),
                    None => deadline,
                };
                let wait = until.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    let (g, _) = flag.cv.wait_timeout(woken, wait).unwrap();
                    woken = g;
                }
            }
            *woken = false;
            drop(woken);
            self.fire_due();
        }
    }
}

struct CoopSleep {
    timers: CoopTimers,
    at: Instant,
    slot: Option<usize>,
}

impl Future for CoopSleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if Instant::now() >= this.at {
            return Poll::Ready(());
        }
        let mut list = this.timers.inner.lock().unwrap();
        if let Some(idx) = this.slot
            && idx < list.len()
            && list[idx].0 == this.at
        {
            list[idx].1 = Some(cx.waker().clone());
        } else {
            let idx = list.len();
            list.push((this.at, Some(cx.waker().clone())));
            this.slot = Some(idx);
        }
        Poll::Pending
    }
}

fn first(args: Vec<HostValue>) -> HostValue {
    args.into_iter().next().unwrap_or_default()
}

fn make_block_fn(
    timers: &CoopTimers,
    delay: Duration,
    driver: ThreadId,
    strays: Arc<AtomicUsize>,
) -> HostFunction {
    let timers = timers.clone();
    HostFunction::new(move |args, _| {
        if thread::current().id() != driver {
            strays.fetch_add(1, Ordering::SeqCst);
        }
        let timers = timers.clone();
        let strays = strays.clone();
        let v = first(args);
        Returned::Block(Box::pin(async move {
            timers.sleep(delay).await;
            if thread::current().id() != driver {
                strays.fetch_add(1, Ordering::SeqCst);
            }
            Ok(v)
        }))
    })
}

#[test]
fn pre_offload_block_completes_cooperatively_on_single_thread() {
    let timers = CoopTimers::default();
    let driver = thread::current().id();
    let strays = Arc::new(AtomicUsize::new(0));
    let block_fn = make_block_fn(&timers, Duration::from_millis(10), driver, strays.clone());
    let rt = Runtime::make()
        .limits(Limits {
            timeout_ms: Some(1000),
            ..Limits::default()
        })
        .globals(move |_| [("blockSync", HostValue::from(block_fn.clone()))]);

    let start = Instant::now();
    let out = timers
        .drive(
            rt.execute_async("return blockSync(42)", &ProgramOptions::new()),
            Duration::from_secs(2),
        )
        .unwrap();
    let took = start.elapsed();
    assert_eq!(out.json().unwrap(), json!(42));
    assert!(
        took < Duration::from_millis(300),
        "pre-offload Returned::Block took {took:?} (expected ~10ms, not timeout)"
    );
    assert_eq!(strays.load(Ordering::SeqCst), 0);
}

#[test]
fn post_offload_block_completes_cooperatively_including_reentrant_depths() {
    let timers = CoopTimers::default();
    let driver = thread::current().id();
    let strays = Arc::new(AtomicUsize::new(0));
    let block_fn = make_block_fn(&timers, Duration::from_millis(10), driver, strays.clone());
    // Direct host functions run on whichever thread executes the VM, so `onWorker()` deterministically
    // confirms we moved to the worker thread before calling `blockSync`.
    let on_worker = HostFunction::direct(move |_, _| {
        Ok(psychoscript::Val::bool(thread::current().id() != driver))
    });
    // Also test a HostFunction::direct that re-enters JS (run_depth > 1) after offloading!
    let direct_call = HostFunction::direct(|ctx, args| {
        let f = args.get(0);
        ctx.call(f, psychoscript::Val::undefined(), &[])
    });
    let rt = Runtime::make()
        .limits(Limits {
            timeout_ms: Some(2000),
            ..Limits::default()
        })
        .globals(move |_| {
            [
                ("blockSync", HostValue::from(block_fn.clone())),
                ("onWorker", HostValue::from(on_worker.clone())),
                ("directCall", HostValue::from(direct_call.clone())),
            ]
        });

    let code = r#"
        const moveOff = () => { while (!onWorker()) {} return true; };
        const o1 = { get x() { return blockSync(10); } };
        const o2 = { toString() { return String(blockSync(20)); } };
        async function* agen() {
            const v = blockSync(30);
            yield v;
        }
        const a = moveOff() && blockSync(1);
        const b = moveOff() && o1.x;
        const c = moveOff() && ("" + o2);
        const d = moveOff() && (await agen().next()).value;
        const e = moveOff() && directCall(() => blockSync(40));
        return [a, b, c, d, e];
    "#;
    let start = Instant::now();
    let out = timers
        .drive(
            rt.execute_async(code, &ProgramOptions::new()),
            Duration::from_secs(3),
        )
        .unwrap();
    let took = start.elapsed();
    assert_eq!(out.json().unwrap(), json!([1, 10, "20", 30, 40]));
    assert!(
        took < Duration::from_millis(1500),
        "post-offload Returned::Block took {took:?}"
    );
    assert_eq!(strays.load(Ordering::SeqCst), 0);
}

#[test]
fn offload_false_block_completes_cooperatively_on_ui_thread() {
    let timers = CoopTimers::default();
    let driver = thread::current().id();
    let strays = Arc::new(AtomicUsize::new(0));
    let block_fn = make_block_fn(&timers, Duration::from_millis(10), driver, strays.clone());
    let rt = Runtime::make()
        .offload(false)
        .limits(Limits {
            timeout_ms: Some(1500),
            ..Limits::default()
        })
        .globals(move |_| [("blockSync", HostValue::from(block_fn.clone()))]);

    let code = r#"
        // Even after > 1ms of compute, offload(false) stays on the UI thread and still yields cooperatively!
        let n = 0;
        for (let i = 0; i < 200000; i++) n += i % 7;
        const getterObj = { get v() { return blockSync(2); } };
        let setSeen = 0;
        const setterObj = { set v(x) { setSeen = blockSync(x); } };
        setterObj.v = 3;
        const strObj = { toString() { return "s" + blockSync(4); } };
        const mapped = [5, 6].map((x) => blockSync(x));
        const jsoned = JSON.stringify({ toJSON() { return blockSync(7); } });
        const iter = {
            i: 0,
            [Symbol.iterator]() { return this; },
            next() { return this.i < 1 ? { value: blockSync(8 + this.i++), done: false } : { value: undefined, done: true }; }
        };
        const fromIter = [];
        for (const x of iter) fromIter.push(x);
        return [n > 0, blockSync(1), getterObj.v, setSeen, "" + strObj, mapped, jsoned, fromIter];
    "#;
    let start = Instant::now();
    let out = timers
        .drive(
            rt.execute_async(code, &ProgramOptions::new()),
            Duration::from_secs(3),
        )
        .unwrap();
    let took = start.elapsed();
    assert_eq!(
        out.json().unwrap(),
        json!([true, 1, 2, 3, "s4", [5, 6], "7", [8]])
    );
    assert!(
        took < Duration::from_millis(1000),
        "offload(false) Returned::Block took {took:?}"
    );
    assert_eq!(strays.load(Ordering::SeqCst), 0);
}

#[test]
fn sequential_nested_ctor_namespace_thenable_and_concurrent_async() {
    for offload in [true, false] {
        let timers = CoopTimers::default();
        let driver = thread::current().id();
        let strays = Arc::new(AtomicUsize::new(0));
        let block_fn = make_block_fn(&timers, Duration::from_millis(5), driver, strays.clone());

        let t_ctor = timers.clone();
        let ctor_fn = HostFunction::new(move |args, _| {
            let t = t_ctor.clone();
            let sum: f64 = args.iter().map(|a| a.as_f64().unwrap_or(0.0)).sum();
            Returned::Block(Box::pin(async move {
                t.sleep(Duration::from_millis(5)).await;
                Ok(HostValue::object([("total", HostValue::Number(sum))]))
            }))
        })
        .constructible();

        let t_ns = timers.clone();
        let ns = Namespace::new(
            |_| Ok(vec![HostString::from("add")]),
            move |_| {
                let t = t_ns.clone();
                HostFunction::new(move |args, _| {
                    let t = t.clone();
                    let v = first(args).as_f64().unwrap_or(0.0);
                    Returned::Block(Box::pin(async move {
                        t.sleep(Duration::from_millis(5)).await;
                        Ok(HostValue::Number(v + 100.0))
                    }))
                })
            },
        );

        let t_then = timers.clone();
        let thenable_fn = HostFunction::new(move |args, _| {
            let t = t_then.clone();
            let v = first(args);
            Returned::Block(Box::pin(async move {
                t.sleep(Duration::from_millis(5)).await;
                Ok(HostValue::object([("val", v)]))
            }))
        })
        .thenable();

        let t_async = timers.clone();
        let slow_async = HostFunction::new_async(move |args, _| {
            let t = t_async.clone();
            async move {
                t.sleep(Duration::from_millis(8)).await;
                Ok(first(args))
            }
        });

        let rt = Runtime::make().offload(offload).globals(move |_| {
            [
                ("blockSync", HostValue::from(block_fn.clone())),
                ("BlockCtor", HostValue::from(ctor_fn.clone())),
                ("ns", HostValue::from(ns.clone())),
                ("thenableBlock", HostValue::from(thenable_fn.clone())),
                ("slowAsync", HostValue::from(slow_async.clone())),
            ]
        });

        let code = r#"
            function b(x) { return blockSync(x) + 1; }
            function a(x) { return b(x) * 2; }
            const seq = blockSync(1) + blockSync(2) + blockSync(3);
            const nested = a(20);
            const constructed = new BlockCtor(10, 25).total;
            const fromNs = ns.add(7);
            const prefetched = blockSync({ get k() { return 99; } }).k;
            const th = (await thenableBlock(55)).val;
            // Concurrent async call launched before blockSync must progress while blockSync waits!
            const p = slowAsync("bg");
            const fg = blockSync("fg");
            const bg = await p;
            // After await (resumed coroutine job!)
            const afterAwait = blockSync("after");
            return [seq, nested, constructed, fromNs, prefetched, th, fg, bg, afterAwait];
        "#;
        let out = timers
            .drive(
                rt.execute_async(code, &ProgramOptions::new()),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            out.json().unwrap(),
            json!([6, 42, 35, 107, 99, 55, "fg", "bg", "after"]),
            "offload={offload}"
        );
        assert_eq!(strays.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn block_error_located_at_call_site_and_interrupt_uncatchable() {
    for offload in [true, false] {
        let timers = CoopTimers::default();
        let t1 = timers.clone();
        let fail_fn = HostFunction::new(move |_, _| {
            let t = t1.clone();
            Returned::Block(Box::pin(async move {
                t.sleep(Duration::from_millis(5)).await;
                Err(HostError::located("TypeError", "boom"))
            }))
        });
        let t2 = timers.clone();
        let int_fn = HostFunction::new(move |_, _| {
            let t = t2.clone();
            Returned::Block(Box::pin(async move {
                t.sleep(Duration::from_millis(5)).await;
                Err(HostValue::Interrupt)
            }))
        });
        let rt = Runtime::make().offload(offload).globals(move |_| {
            [
                ("failBlock", HostValue::from(fail_fn.clone())),
                ("intBlock", HostValue::from(int_fn.clone())),
            ]
        });

        // Caught error: standard TypeError with stack pointing to call site
        let caught_code = "let info;
try {
  failBlock();
} catch (e) {
  info = [e instanceof TypeError, e.name, e.message, e.stack.includes(':3:')];
}
return info;";
        let out = timers
            .drive(
                rt.execute_async(caught_code, &ProgramOptions::new()),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            out.json().unwrap(),
            json!([true, "TypeError", "boom", true]),
            "offload={offload}"
        );

        // Uncaught error: diagnostic location matches call line 2
        let uncaught_code = "const x = 1;
failBlock();
return x;";
        let out = timers
            .drive(
                rt.execute_async(uncaught_code, &ProgramOptions::new()),
                Duration::from_secs(2),
            )
            .unwrap();
        let diag = out.result.unwrap_err();
        assert_eq!(diag.location.map(|l| l.0), Some(2));
        assert!(diag.message_lossy().contains("boom"));

        // Interrupt: uncatchable by try/catch, returns Err(Interrupted)
        let int_code = "try { intBlock(); } catch (e) { return 'caught'; } return 'done';";
        let res = timers.drive(
            rt.execute_async(int_code, &ProgramOptions::new()),
            Duration::from_secs(2),
        );
        assert!(res.is_err(), "expected Interrupted (offload={offload})");
    }
}

#[test]
fn timeout_fires_while_block_is_pending() {
    let driver = thread::current().id();
    for (offload, post_offload, clock, timeout_ms, min_ms, max_ms) in [
        (false, false, Clock::Wall, 40, 30, 500),
        (true, false, Clock::Wall, 40, 30, 500),
        (true, true, Clock::Wall, 80, 60, 1000),
        // Clock::ThreadCpu backstop is 10x timeout_ms (30ms -> 300ms; 60ms -> 600ms post-offload for GC_STRESS headroom)
        (false, false, Clock::ThreadCpu, 30, 250, 1500),
        (true, true, Clock::ThreadCpu, 60, 500, 3000),
    ] {
        let on_worker = HostFunction::direct(move |_, _| {
            Ok(psychoscript::Val::bool(thread::current().id() != driver))
        });
        let rt = Runtime::make()
            .offload(offload)
            .limits(Limits {
                timeout_ms: Some(timeout_ms),
                clock,
                ..Limits::default()
            })
            .globals(move |_| {
                [
                    ("onWorker", HostValue::from(on_worker.clone())),
                    (
                        "hangBlock",
                        HostValue::from(HostFunction::new(|_, _| {
                            Returned::Block(Box::pin(std::future::pending()))
                        })),
                    ),
                ]
            });
        let code = if post_offload {
            "while (!onWorker()) { let k = 0; while (k < 2000) k++; } hangBlock(); return 1;"
        } else {
            "hangBlock(); return 1;"
        };
        let timers = CoopTimers::default();
        let start = Instant::now();
        let out = timers
            .drive(
                rt.execute_async(code, &ProgramOptions::new()),
                Duration::from_secs(3),
            )
            .unwrap();
        let took = start.elapsed();
        let diag = out.result.unwrap_err();
        assert_eq!(
            diag.kind,
            DiagnosticKind::TimeoutExceeded,
            "offload={offload} post={post_offload} clock={clock:?}"
        );
        assert!(
            took >= Duration::from_millis(min_ms) && took < Duration::from_millis(max_ms),
            "offload={offload} post={post_offload} clock={clock:?}: took {took:?}"
        );
    }
}

#[test]
fn dropping_future_cancels_block_on_driving_thread_and_cleans_up_lends() {
    struct DropWatch {
        dropped_on: Arc<Mutex<Option<ThreadId>>>,
        _ta: Option<TypedArray>,
    }
    impl Future for DropWatch {
        type Output = Result<HostValue, HostValue>;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Pending
        }
    }
    impl Drop for DropWatch {
        fn drop(&mut self) {
            *self.dropped_on.lock().unwrap() = Some(thread::current().id());
        }
    }

    for (offload, spin) in [(false, false), (true, false), (true, true)] {
        let driver = thread::current().id();
        let dropped_on = Arc::new(Mutex::new(None));
        let leaked_handle: Arc<Mutex<Option<TypedArray>>> = Arc::new(Mutex::new(None));
        let started = Arc::new(AtomicBool::new(false));

        let d = dropped_on.clone();
        let l = leaked_handle.clone();
        let s = started.clone();
        let on_worker = HostFunction::direct(move |_, _| {
            Ok(psychoscript::Val::bool(thread::current().id() != driver))
        });
        let rt = Runtime::make().offload(offload).globals(move |_| {
            let d = d.clone();
            let l = l.clone();
            let s = s.clone();
            [
                ("onWorker", HostValue::from(on_worker.clone())),
                (
                    "hangWithBuf",
                    HostValue::from(HostFunction::new(move |args, _| {
                        let ta = match args.into_iter().next() {
                            Some(HostValue::TypedArray(ta)) => Some(ta),
                            _ => None,
                        };
                        *l.lock().unwrap() = ta.clone();
                        s.store(true, Ordering::SeqCst);
                        Returned::Block(Box::pin(DropWatch {
                            dropped_on: d.clone(),
                            _ta: ta,
                        }))
                    })),
                ),
            ]
        });

        let code = if spin {
            "while (!onWorker()) {} const b = new Float32Array([1, 2, 3]); hangWithBuf(b);"
        } else {
            "const b = new Float32Array([1, 2, 3]); hangWithBuf(b);"
        };

        let opts = ProgramOptions::new();
        let mut fut = Box::pin(rt.execute_async(code, &opts));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) {
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert!(Instant::now() < deadline, "never reached hangWithBuf");
            thread::sleep(Duration::from_millis(1));
        }
        // Poll once more so ToHome::Await (when offloaded) is received by Worker::poll
        let _ = fut.as_mut().poll(&mut cx);
        // While pending, the lent handle still holds the bytes
        let ta_before = leaked_handle.lock().unwrap().clone().unwrap();
        assert_eq!(ta_before.values(), vec![1.0, 2.0, 3.0]);

        drop(fut);

        assert_eq!(
            *dropped_on.lock().unwrap(),
            Some(driver),
            "offload={offload} spin={spin}: future must drop on driving thread"
        );
        assert!(
            ta_before.with_bytes(|b| b.is_empty()),
            "offload={offload} spin={spin}: lent TypedArray must be emptied on drop"
        );
    }
}

#[test]
fn suspender_refuses_while_block_is_pending() {
    for (offload, spin) in [(false, false), (true, false), (true, true)] {
        let timers = CoopTimers::default();
        let in_block = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));

        let driver = thread::current().id();
        let on_worker = HostFunction::direct(move |_, _| {
            Ok(psychoscript::Val::bool(thread::current().id() != driver))
        });
        let in_b = in_block.clone();
        let rel = release.clone();
        let ws = waker_slot.clone();
        let rt = Runtime::make().offload(offload).globals(move |_| {
            let in_b = in_b.clone();
            let rel = rel.clone();
            let ws = ws.clone();
            [
                ("onWorker", HostValue::from(on_worker.clone())),
                (
                    "gatedBlock",
                    HostValue::from(HostFunction::new(move |_, _| {
                        in_b.store(true, Ordering::SeqCst);
                        let rel = rel.clone();
                        let ws = ws.clone();
                        Returned::Block(Box::pin(std::future::poll_fn(move |cx| {
                            if rel.load(Ordering::SeqCst) {
                                Poll::Ready(Ok(HostValue::Number(99.0)))
                            } else {
                                *ws.lock().unwrap() = Some(cx.waker().clone());
                                Poll::Pending
                            }
                        })))
                    })),
                ),
            ]
        });

        let code = if spin {
            "while (!onWorker()) {} return gatedBlock();"
        } else {
            "return gatedBlock();"
        };
        let program = rt.program(code, &ProgramOptions::new());
        let suspender = program.suspender();
        let in_b2 = in_block.clone();
        let rel2 = release.clone();
        let ws2 = waker_slot.clone();

        let suspend_result: Result<RunOutcome, SuspendError> = thread::scope(|s| {
            let handle = s.spawn(move || {
                while !in_b2.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
                let err = suspender.suspend(None);
                rel2.store(true, Ordering::SeqCst);
                if let Some(w) = ws2.lock().unwrap().take() {
                    w.wake();
                }
                err
            });
            let out = timers
                .drive(program.run_resumable_async(), Duration::from_secs(3))
                .unwrap();
            let RunOutcome::Done(done) = out else {
                panic!("expected Done, not Suspended");
            };
            assert_eq!(done.json().unwrap(), json!(99));
            handle.join().unwrap()
        });

        let err = suspend_result.expect_err("suspend must be refused during Returned::Block");
        assert_eq!(
            err.running.len(),
            1,
            "offload={offload} spin={spin}: {err:?}"
        );
        assert_eq!(err.running[0].path, "gatedBlock");
    }
}

#[test]
fn slice_ms_excludes_block_wait_time_for_wall_and_thread_cpu() {
    let driver = thread::current().id();
    for (offload, post_offload, clock) in [
        (false, false, Clock::Wall),
        (true, false, Clock::Wall),
        (true, true, Clock::Wall),
        (false, false, Clock::ThreadCpu),
        (true, false, Clock::ThreadCpu),
        (true, true, Clock::ThreadCpu),
    ] {
        let timers = CoopTimers::default();
        let t = timers.clone();
        let on_worker = HostFunction::direct(move |_, _| {
            Ok(psychoscript::Val::bool(thread::current().id() != driver))
        });
        let slice = if post_offload { 100 } else { 50 };
        let wait_ms = if post_offload { 120 } else { 70 };
        let rt = Runtime::make()
            .offload(offload)
            .limits(Limits {
                slice_ms: Some(slice),
                clock,
                ..Limits::default()
            })
            .globals(move |_| {
                let t = t.clone();
                [
                    ("onWorker", HostValue::from(on_worker.clone())),
                    (
                        "blockWait",
                        HostValue::from(HostFunction::new(move |_, _| {
                            let t = t.clone();
                            Returned::Block(Box::pin(async move {
                                t.sleep(Duration::from_millis(wait_ms)).await;
                                Ok(HostValue::Number(1.0))
                            }))
                        })),
                    ),
                ]
            });

        let code = if post_offload {
            "while (!onWorker()) { let k = 0; while (k < 2000) k++; } return blockWait() + blockWait() + blockWait();"
        } else {
            "return blockWait() + blockWait() + blockWait();"
        };
        // 3 x 70ms = 210ms of Returned::Block wait under a 50ms slice must succeed!
        let out = timers
            .drive(
                rt.execute_async(code, &ProgramOptions::new()),
                Duration::from_secs(3),
            )
            .unwrap();
        assert_eq!(
            out.json().unwrap(),
            json!(3),
            "offload={offload} post={post_offload} clock={clock:?}: {:?}",
            out.result
        );
    }
}

#[test]
fn typed_array_zero_copy_lend_across_block() {
    for offload in [false, true] {
        let timers = CoopTimers::default();
        let t = timers.clone();
        let saved_handle: Arc<Mutex<Option<TypedArray>>> = Arc::new(Mutex::new(None));
        let sh = saved_handle.clone();
        let rt = Runtime::make().offload(offload).globals(move |_| {
            let t = t.clone();
            let sh = sh.clone();
            [(
                "scaleInPlace",
                HostValue::from(HostFunction::new(move |args, _| {
                    let t = t.clone();
                    let sh = sh.clone();
                    let HostValue::TypedArray(ta) = first(args) else {
                        return Returned::Now(Err(HostError::new("expected TypedArray").into()));
                    };
                    *sh.lock().unwrap() = Some(ta.clone());
                    Returned::Block(Box::pin(async move {
                        t.sleep(Duration::from_millis(10)).await;
                        ta.with_bytes_mut(|bytes| {
                            for chunk in bytes.as_chunks_mut::<4>().0 {
                                let v = f32::from_le_bytes(*chunk);
                                *chunk = (v * 10.0).to_le_bytes();
                            }
                        });
                        Ok(HostValue::TypedArray(ta))
                    }))
                })),
            )]
        });

        // Both a retained variable (checking identity === and in-place mutation) and an ephemeral
        // TypedArray (verifying GC cannot collect the lent buffer while Returned::Block waits).
        let code = r#"
            const a = new Float32Array([1, 2, 3]);
            const b = scaleInPlace(a);
            const sameBuf = a.buffer === b.buffer;
            const c = scaleInPlace(new Float32Array([4, 5]));
            return [sameBuf, Array.from(a), Array.from(c)];
        "#;
        let out = timers
            .drive(
                rt.execute_async(code, &ProgramOptions::new()),
                Duration::from_secs(2),
            )
            .unwrap();
        assert_eq!(
            out.json().unwrap(),
            json!([true, [10, 20, 30], [40, 50]]),
            "offload={offload}"
        );
        // After the call returns, the saved host handle must be empty
        let handle = saved_handle.lock().unwrap().take().unwrap();
        assert!(handle.with_bytes(|b| b.is_empty()));
    }
}

#[test]
fn session_call_with_block_works() {
    let rt = Runtime::make().globals(|_| {
        [(
            "blockSync",
            HostValue::from(HostFunction::new(|args, _| {
                let v = first(args);
                Returned::Block(Box::pin(async move {
                    // Ready after yielding once
                    let mut yielded = false;
                    std::future::poll_fn(|cx| {
                        if yielded {
                            Poll::Ready(())
                        } else {
                            yielded = true;
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                    })
                    .await;
                    Ok(v)
                }))
            })),
        )]
    });
    let (mut session, start) = rt.session(
        "return { f(x) { return blockSync(x) + 1; } }",
        &ProgramOptions::new(),
    );
    assert!(start.result.is_ok());
    let out = session.call("f", &[Data::from_json(&json!(41))]);
    assert_eq!(out.json().unwrap(), json!(42));
}
