//! Integration tests for `LiveSession`, `Root`, `HostCtx::local_fn`, typed thread-local data,
//! and zero-copy `HostCtx` inspection/mutation primitives.

#![cfg(feature = "compiler")]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use psychoscript::{
    Clock, DiagnosticKind, HostFunction, HostValue, Limits, ProgramOptions, Root, Runtime, Val,
};

struct DropGuard(Rc<Cell<usize>>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

#[test]
fn enter_borrows_local_stack_and_drains_microtasks() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .expect("live session should start");

    let mut local_vec: Vec<String> = Vec::new();
    let out = session
        .enter(|ctx| {
            let f = ctx
                .eval_module(
                    r#"
                    let seen = [];
                    return {
                        trigger(x) {
                            seen.push("sync:" + x);
                            Promise.resolve(x)
                                .then(v => { seen.push("m1:" + v); return v * 10; })
                                .then(v => { seen.push("m2:" + v); });
                            return x + 1;
                        },
                        drain() { return seen.join(","); }
                    };
                    "#,
                    "driver.js",
                )
                .unwrap();
            let trigger = ctx.get(f, "trigger").unwrap();
            let drain = ctx.get(f, "drain").unwrap();
            let r = ctx.call(trigger, f, &[Val::num(7.0)]).unwrap();
            local_vec.push(format!("returned={}", r.as_f64().unwrap()));
            ctx.set_global("__drain", drain).unwrap();
            ctx.set_global("__holder", f).unwrap();
            r.as_f64().unwrap()
        })
        .expect("enter should succeed");

    assert_eq!(out, 8.0);
    assert_eq!(local_vec, vec!["returned=8"]);

    // Microtasks queued during the first `enter` must have been drained before `enter` returned!
    let drained = session
        .enter(|ctx| {
            let drain = ctx.get_global("__drain").unwrap();
            let holder = ctx.get_global("__holder").unwrap();
            let res = ctx.call(drain, holder, &[]).unwrap();
            ctx.text(res).unwrap().into_owned()
        })
        .expect("second enter should succeed");
    assert_eq!(drained, "sync:7,m1:7,m2:70");
}

#[test]
fn timeout_and_thread_cpu_clock_and_fatal_stickiness() {
    // 1. Per-entry timeout resets across sleeps between entries (Wall clock).
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(150),
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let spin_mod = rt
        .compile_module(
            r#"
            return {
                work() { let s = 0; for (let i = 0; i < 5000; i++) s += i; return s; },
                spin() { let n = 0; while (true) n++; }
            };
            "#,
            "spin.js",
        )
        .unwrap();

    let api_root = session
        .enter(|ctx| {
            let api = ctx.eval_compiled(&spin_mod).unwrap();
            ctx.root(api).unwrap()
        })
        .unwrap();

    std::thread::sleep(Duration::from_millis(180));
    let sum = session
        .enter(|ctx| {
            let api = ctx.get_root(api_root).unwrap();
            let work = ctx.get(api, "work").unwrap();
            ctx.call(work, api, &[]).unwrap().as_f64().unwrap()
        })
        .expect("per-entry timeout should reset between enter() calls");
    assert_eq!(sum, (4999.0 * 5000.0) / 2.0);
    assert!(!session.is_fatal());

    // 2. Infinite loop triggers TimeoutExceeded and leaves session permanently fatal.
    let mut saw_fatal_in_ctx = false;
    let err = session
        .enter(|ctx| {
            let api = ctx.get_root(api_root).unwrap();
            let spin = ctx.get(api, "spin").unwrap();
            let res = ctx.call(spin, api, &[]);
            assert!(res.is_err());
            saw_fatal_in_ctx = ctx.is_fatal();
        })
        .unwrap_err();
    assert!(saw_fatal_in_ctx);
    assert_eq!(err.kind, DiagnosticKind::TimeoutExceeded);
    assert!(session.is_fatal());

    // Subsequent enter() fails immediately without running closure.
    let mut ran_after_fatal = false;
    let err2 = session
        .enter(|_| {
            ran_after_fatal = true;
        })
        .unwrap_err();
    assert!(!ran_after_fatal);
    assert_eq!(err2.kind, DiagnosticKind::TimeoutExceeded);
    assert_eq!(err2.message, err.message);

    // 3. Clock::ThreadCpu also enforces timeout cleanly inside LiveSession::enter.
    let rt_cpu = Runtime::make().limits(Limits {
        timeout_ms: Some(120),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut cpu_session = rt_cpu
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let cpu_err = cpu_session
        .enter(|ctx| {
            let m = ctx
                .eval_module("return () => { let x = 0; while (true) x++; };", "cpu.js")
                .unwrap();
            let _ = ctx.call(m, Val::undefined(), &[]);
        })
        .unwrap_err();
    assert_eq!(cpu_err.kind, DiagnosticKind::TimeoutExceeded);
    assert!(cpu_session.is_fatal());
}

#[test]
fn root_lifecycle_gc_survival_cross_session_and_stale_rejection() {
    let rt = Runtime::make();
    let mut s1 = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let mut s2 = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // Pin an object, a string, and an array; drop all JS references and churn allocations.
    let (obj_root, str_root, arr_root) = s1
        .enter(|ctx| {
            let obj = ctx.object();
            let hello = ctx.string("hello-pinned-string");
            ctx.set(obj, "msg", hello).unwrap();
            ctx.set(obj, "num", Val::num(42.0)).unwrap();

            let arr = ctx.array(&[Val::num(10.0), Val::num(20.0), hello]);
            (
                ctx.root(obj).unwrap(),
                ctx.root(hello).unwrap(),
                ctx.root(arr).unwrap(),
            )
        })
        .unwrap();

    // Allocate lots of transient garbage and force full collections.
    s1.enter(|ctx| {
        let _ = ctx
            .eval_module(
                "let tmp = []; for (let i = 0; i < 4000; i++) tmp.push({ k: 'trash_' + i, i }); tmp = null;",
                "churn.js",
            )
            .unwrap();
    })
    .unwrap();
    s1.collect_garbage();
    s1.gc_step();
    s1.collect_garbage();

    // Pinned roots survived GC completely intact!
    s1.enter(|ctx| {
        let obj = ctx.get_root(obj_root).expect("obj root alive");
        assert_eq!(ctx.get(obj, "num").unwrap().as_f64(), Some(42.0));
        let msg = ctx.get(obj, "msg").unwrap();
        assert_eq!(ctx.text(msg).as_deref(), Some("hello-pinned-string"));

        let s = ctx.get_root(str_root).expect("str root alive");
        assert_eq!(ctx.text(s).as_deref(), Some("hello-pinned-string"));

        let arr = ctx.get_root(arr_root).expect("arr root alive");
        assert_eq!(ctx.get_index(arr, 1).unwrap().as_f64(), Some(20.0));
        let item2 = ctx.get_index(arr, 2).unwrap();
        assert_eq!(ctx.text(item2).as_deref(), Some("hello-pinned-string"));
    })
    .unwrap();

    // Cross-session root rejection: s2 rejects s1's roots and cannot unroot them.
    let s2_root = s2
        .enter(|ctx| {
            assert!(ctx.get_root(obj_root).is_none());
            ctx.unroot(obj_root);
            let o = ctx.object();
            ctx.set(o, "session", Val::num(2.0)).unwrap();
            ctx.root(o).unwrap()
        })
        .unwrap();
    s2.unroot(&[obj_root, str_root]);

    // s1's roots are still intact, and s1 rejects s2's root.
    s1.enter(|ctx| {
        assert!(ctx.get_root(obj_root).is_some());
        assert!(ctx.get_root(s2_root).is_none());
    })
    .unwrap();

    // Unroot via LiveSession::unroot (O(1), no JS call), then reuse the slot and verify stale Root fails.
    s1.unroot(&[obj_root]);
    let reused_root = s1
        .enter(|ctx| {
            assert!(ctx.get_root(obj_root).is_none());
            let fresh = ctx.object();
            ctx.set(fresh, "fresh", Val::bool(true)).unwrap();
            let r2 = ctx.root(fresh).unwrap();
            // Stale handle STILL returns None even after its slot was reused!
            assert!(ctx.get_root(obj_root).is_none());
            assert_ne!(obj_root, r2);
            assert_eq!(
                ctx.get(ctx.get_root(r2).unwrap(), "fresh")
                    .unwrap()
                    .as_bool(),
                Some(true)
            );
            r2
        })
        .unwrap();

    // Unroot via HostCtx::unroot and double-unroot safety.
    s1.enter(|ctx| {
        ctx.unroot(reused_root);
        ctx.unroot(reused_root);
        assert!(ctx.get_root(reused_root).is_none());
    })
    .unwrap();
    s1.unroot(&[str_root, arr_root, obj_root]);
}

#[test]
fn root_satb_write_barrier_keeps_object_pinned_mid_gc_cycle() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // Allocate enough objects to push GC past threshold, then interleave gc_step with pinning.
    let mut pinned: Vec<Root> = Vec::new();
    for round in 0..8 {
        let r = session
            .enter(|ctx| {
                let _ = ctx
                    .eval_module(
                        "let g = []; for (let i = 0; i < 2000; i++) g.push({ v: i }); g = null;",
                        "alloc.js",
                    )
                    .unwrap();
                let o = ctx.object();
                let tag = ctx.string(&format!("round-{round}"));
                ctx.set(o, "tag", tag).unwrap();
                ctx.root(o).unwrap()
            })
            .unwrap();
        pinned.push(r);
        session.gc_step();
    }
    session.collect_garbage();

    session
        .enter(|ctx| {
            for (round, &r) in pinned.iter().enumerate() {
                let o = ctx.get_root(r).expect("pinned root must survive SATB");
                let tag = ctx.get(o, "tag").unwrap();
                assert_eq!(
                    ctx.text(tag).as_deref(),
                    Some(format!("round-{round}").as_str())
                );
            }
        })
        .unwrap();
    session.unroot(&pinned);
}

#[test]
fn local_fn_non_send_reentrant_and_gc_reclaimed() {
    let rt = Runtime::make().globals(|_| {
        // A regular host function that takes functions to prove local_fn is excluded from hosted().
        let check_hosted =
            HostFunction::new(|args, _| Ok(HostValue::from(args.len() as f64))).takes_functions();
        vec![("checkHosted", HostValue::Function(check_hosted))]
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // 1. Non-Send Rc<Cell<usize>> captured in local_fn + re-entrant Rust -> JS -> local_fn -> JS!
    let calls = Rc::new(Cell::new(0usize));
    let drops = Rc::new(Cell::new(0usize));

    let result = session
        .enter(|ctx| {
            let calls_clone = calls.clone();
            let guard = DropGuard(drops.clone());
            let js_helper = ctx
                .eval_module("return (n) => n * 3;", "helper.js")
                .unwrap();
            let helper_root = ctx.root(js_helper).unwrap();

            let cb = ctx
                .local_fn("reentrantCb", move |ctx, args| {
                    let _keep = &guard;
                    calls_clone.set(calls_clone.get() + 1);
                    let n = args.get(0).as_f64().unwrap_or(0.0);
                    let helper = ctx.get_root(helper_root).unwrap();
                    let tripled = ctx.call(helper, Val::undefined(), &[Val::num(n)])?;
                    Ok(Val::num(tripled.as_f64().unwrap() + 1.0))
                })
                .unwrap();

            ctx.set_global("myCb", cb).unwrap();

            // Passing local_fn to a takes_functions host fn must NOT expose it via hosted().
            let crossed = ctx.eval_module("return checkHosted(myCb);", "cross.js");
            assert!(
                crossed.is_err(),
                "local_fn must not cross via hosted() cloning"
            );

            // Invoke re-entrantly: Rust -> JS -> local_fn -> JS -> Rust.
            let runner = ctx
                .eval_module("return () => myCb(10) + myCb(5);", "run.js")
                .unwrap();
            let r = ctx.call(runner, Val::undefined(), &[]).unwrap();
            ctx.unroot(helper_root);
            r.as_f64().unwrap()
        })
        .unwrap();

    assert_eq!(result, (10.0 * 3.0 + 1.0) + (5.0 * 3.0 + 1.0));
    assert_eq!(calls.get(), 2);
    assert_eq!(drops.get(), 0, "cb is still referenced by global myCb");

    // Still alive across GC while referenced!
    session.collect_garbage();
    assert_eq!(drops.get(), 0);

    // Drop JS reference and collect garbage -> closure MUST be automatically reclaimed!
    session
        .enter(|ctx| {
            ctx.set_global("myCb", Val::undefined()).unwrap();
        })
        .unwrap();
    session.collect_garbage();
    assert_eq!(
        drops.get(),
        1,
        "local_fn closure must be dropped automatically when GC sweeps its JS function"
    );

    // 2. Churn 500 ephemeral local_fns to verify slot reuse and full GC reclamation.
    let churn_drops = Rc::new(Cell::new(0usize));
    for i in 0..500usize {
        let g = DropGuard(churn_drops.clone());
        session
            .enter(|ctx| {
                let f = ctx
                    .local_fn("ephemeral", move |_, args| {
                        let _keep = &g;
                        Ok(Val::num(args.get(0).as_f64().unwrap_or(0.0) + i as f64))
                    })
                    .unwrap();
                let out = ctx.call(f, Val::undefined(), &[Val::num(1.0)]).unwrap();
                assert_eq!(out.as_f64(), Some(i as f64 + 1.0));
            })
            .unwrap();
        if i % 100 == 99 {
            session.collect_garbage();
        }
    }
    session.collect_garbage();
    assert_eq!(churn_drops.get(), 500);

    // 3. Dropping LiveSession drops any still-live local_fns cleanly.
    let drop_on_session_drop = Rc::new(Cell::new(0usize));
    {
        let mut s_drop = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        let g = DropGuard(drop_on_session_drop.clone());
        s_drop
            .enter(|ctx| {
                let f = ctx
                    .local_fn("kept", move |_, _| {
                        let _keep = &g;
                        Ok(Val::undefined())
                    })
                    .unwrap();
                ctx.set_global("kept", f).unwrap();
            })
            .unwrap();
        assert_eq!(drop_on_session_drop.get(), 0);
    }
    assert_eq!(drop_on_session_drop.get(), 1);
}

#[test]
fn typed_data_shared_between_session_and_host_ctx() {
    struct UiState {
        nodes: Rc<RefCell<Vec<String>>>,
        frame: u64,
    }

    let rt = Runtime::make();
    let mut s1 = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let mut s2 = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    assert!(s1.with_data::<UiState, _>(|s| s.frame).is_none());

    let shared_nodes = Rc::new(RefCell::new(Vec::new()));
    s1.set_data(UiState {
        nodes: shared_nodes.clone(),
        frame: 1,
    });
    s2.set_data(42u32);

    // Independent LiveSessions on the same thread do not conflict on RefCell borrows.
    let nested = s1.with_data_mut::<UiState, _>(|st1| {
        st1.frame += 1;
        s2.with_data_mut::<u32, _>(|v2| {
            *v2 += 8;
            (st1.frame, *v2)
        })
    });
    assert_eq!(nested, Some(Some((2, 50))));

    // Access via HostCtx inside enter() AND inside a local_fn called from JS!
    s1.enter(|ctx| {
        ctx.set_data("label-text".to_owned());
        let push_node = ctx
            .local_fn("pushNode", |ctx, args| {
                let text = ctx.text(args.get(0)).unwrap().into_owned();
                let prefix = ctx
                    .with_data::<String, _>(|s| s.clone())
                    .unwrap_or_default();
                ctx.with_data_mut::<UiState, _>(|st| {
                    st.nodes
                        .borrow_mut()
                        .push(format!("{prefix}:{text}:f{}", st.frame));
                });
                Ok(Val::undefined())
            })
            .unwrap();
        ctx.set_global("pushNode", push_node).unwrap();
        let _ = ctx
            .eval_module("pushNode('div'); pushNode('span');", "render.js")
            .unwrap();
    })
    .unwrap();

    assert_eq!(
        *shared_nodes.borrow(),
        vec!["label-text:div:f2", "label-text:span:f2"]
    );

    // Replacing data drops the old value cleanly outside any RefCell borrow.
    let data_drops = Rc::new(Cell::new(0usize));
    s1.set_data(DropGuard(data_drops.clone()));
    assert_eq!(data_drops.get(), 0);
    s1.set_data(DropGuard(data_drops.clone()));
    assert_eq!(data_drops.get(), 1);
    drop(s1);
    assert_eq!(data_drops.get(), 2);
}

#[test]
fn is_frozen_and_aba_safe_object_id() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // 1. is_frozen & basic object_id behavior.
    let (kept_root, kept_id, dead_ids) = session
        .enter(|ctx| {
            assert!(!ctx.is_frozen(Val::undefined()));
            assert!(!ctx.is_frozen(Val::num(1.0)));
            assert!(ctx.object_id(Val::undefined()).is_none());
            assert!(ctx.object_id(Val::num(1.0)).is_none());
            let hi = ctx.string("hi");
            assert!(ctx.object_id(hi).is_none());

            let plain = ctx.object();
            assert!(!ctx.is_frozen(plain));

            let frozen = ctx
                .eval_module("return Object.freeze({ tag: 'button', x: 1 });", "f.js")
                .unwrap();
            assert!(ctx.is_frozen(frozen));

            let id1 = ctx.object_id(frozen).expect("object has id");
            let id1_again = ctx.object_id(frozen).expect("object id is stable");
            assert_eq!(id1, id1_again);
            assert_ne!(id1, ctx.object_id(plain).unwrap());

            // Allocate 200 short-lived objects and record all their object_ids.
            let mut dead = HashSet::new();
            for _ in 0..200 {
                let tmp = ctx.object();
                assert!(dead.insert(ctx.object_id(tmp).unwrap()));
            }
            (ctx.root(frozen).unwrap(), id1, dead)
        })
        .unwrap();

    // Sweep all 200 dead objects so their heap slots enter the free list.
    session.collect_garbage();

    // Allocate 400 new objects (reusing those exact freed heap slots!) and verify:
    // - kept object STILL has the exact same object_id
    // - NONE of the newly allocated objects collide with any dead object_id (ABA-safe!)
    session
        .enter(|ctx| {
            let kept = ctx.get_root(kept_root).unwrap();
            assert!(ctx.is_frozen(kept));
            assert_eq!(ctx.object_id(kept), Some(kept_id));

            let mut new_ids = HashSet::new();
            for _ in 0..400 {
                let fresh = ctx.object();
                let id = ctx.object_id(fresh).unwrap();
                assert!(
                    !dead_ids.contains(&id),
                    "ABA collision: reused heap slot returned old object_id {id}"
                );
                assert!(new_ids.insert(id));
            }
        })
        .unwrap();
    session.unroot(&[kept_root]);
}

#[test]
fn new_bytes_get_set_global_for_each_own_format_val_and_is_fatal() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            // 1. new_bytes creates a real Uint8Array directly with zero JS call.
            let bytes_val = ctx.new_bytes(&[10, 20, 30, 40]);
            assert_eq!(ctx.bytes(bytes_val), Some(&[10u8, 20, 30, 40][..]));
            ctx.bytes_mut(bytes_val).unwrap()[2] = 99;
            ctx.set_global("myBytes", bytes_val).unwrap();
            let check = ctx
                .eval_module(
                    "return (myBytes instanceof Uint8Array) && myBytes.byteLength === 4 && myBytes[2] === 99;",
                    "bytes.js",
                )
                .unwrap();
            assert_eq!(check.as_bool(), Some(true));

            // 2. get_global lazily resolves built-ins & reads custom globals.
            let u8_ctor = ctx.get_global("Uint8Array").unwrap();
            assert_eq!(ctx.type_of(u8_ctor), "function");
            let missing = ctx.get_global("definitelyNotDefined").unwrap();
            assert!(missing.is_undefined());
            let my_bytes = ctx.get_global("myBytes").unwrap();
            assert_eq!(ctx.bytes(my_bytes), Some(&[10u8, 20, 99, 40][..]));

            // 3. for_each_own: plain object (fast path) skipping Symbol.toStringTag & non-enumerable.
            let plain = ctx
                .eval_module(
                    r#"
                    const o = { a: 1, b: "two", [Symbol.toStringTag]: "HiddenSym" };
                    Object.defineProperty(o, "secret", { value: 999, enumerable: false });
                    return o;
                    "#,
                    "own1.js",
                )
                .unwrap();
            let mut visited = Vec::new();
            ctx.for_each_own(plain, |k, v| {
                visited.push((k.to_owned(), v.as_f64()));
                Ok(())
            })
            .unwrap();
            assert_eq!(visited, vec![("a".to_owned(), Some(1.0)), ("b".to_owned(), None)]);

            // for_each_own: integer key order + getters + throwing getter + early abort.
            let getter_obj = ctx
                .eval_module(
                    r#"
                    return {
                        z: 1,
                        "2": 20,
                        "0": 0,
                        get computed() { return 77; },
                        [Symbol.toStringTag]: "SkipMe",
                    };
                    "#,
                    "own2.js",
                )
                .unwrap();
            let mut entries = Vec::new();
            ctx.for_each_own(getter_obj, |k, v| {
                entries.push((k.to_owned(), v.as_f64().unwrap()));
                Ok(())
            })
            .unwrap();
            assert_eq!(
                entries,
                vec![
                    ("0".to_owned(), 0.0),
                    ("2".to_owned(), 20.0),
                    ("z".to_owned(), 1.0),
                    ("computed".to_owned(), 77.0),
                ]
            );

            // Early abort stops iteration.
            let mut count = 0;
            let stop_err = ctx.for_each_own(plain, |_, _| {
                count += 1;
                Err(Val::num(123.0))
            });
            assert_eq!(count, 1);
            assert_eq!(stop_err.unwrap_err().as_f64(), Some(123.0));

            // Non-objects are safe no-ops.
            ctx.for_each_own(Val::null(), |_, _| panic!("should not visit"))
                .unwrap();

            // 4. is_fatal distinguishes `throw undefined` from fatal VM termination.
            let throw_undef = ctx
                .eval_module("return () => { throw undefined; };", "throw_undef.js")
                .unwrap();
            let err = ctx.call(throw_undef, Val::undefined(), &[]).unwrap_err();
            assert!(err.is_undefined());
            assert!(!ctx.is_fatal(), "throw undefined must NOT set is_fatal()");

            // 5. format_val formats values safely without invoking JS getters or toString().
            let tricky = ctx
                .eval_module(
                    r#"
                    let sideEffects = 0;
                    const err = new TypeError("bad input");
                    const nested = { a: { b: [1, 2] }, re: /abc/gi, map: new Map([["k", 1]]) };
                    const guarded = {
                        ok: 1,
                        get trap() { sideEffects++; return "boom"; },
                        toString() { sideEffects++; return "trap"; },
                    };
                    return { err, nested, guarded, arr: [1, "hi", true], getSideEffects: () => sideEffects };
                    "#,
                    "fmt.js",
                )
                .unwrap_or_else(|e| panic!("fmt.js failed: {}", ctx.format_val(e)));
            let err_val = ctx.get(tricky, "err").unwrap();
            assert_eq!(ctx.format_val(err_val), "TypeError: bad input");
            let nested_val = ctx.get(tricky, "nested").unwrap();
            let nested_str = ctx.format_val(nested_val);
            assert!(nested_str.contains("/abc/gi"), "got: {nested_str}");
            assert!(nested_str.contains("Map(1)"), "got: {nested_str}");
            let guarded_val = ctx.get(tricky, "guarded").unwrap();
            let guarded_str = ctx.format_val(guarded_val);
            assert!(guarded_str.contains("[Getter]"), "got: {guarded_str}");
            let arr_val = ctx.get(tricky, "arr").unwrap();
            assert_eq!(ctx.format_val(arr_val), "[1, \"hi\", true]");
            assert_eq!(ctx.format_val(bytes_val), "Uint8Array(4)");
            assert_eq!(ctx.format_val(Val::undefined()), "undefined");
            let plain_str = ctx.string("plain");
            assert_eq!(ctx.format_val(plain_str), "plain");

            // Confirm format_val invoked ZERO JS code!
            let get_se = ctx.get(tricky, "getSideEffects").unwrap();
            assert_eq!(ctx.call(get_se, tricky, &[]).unwrap().as_f64(), Some(0.0));
        })
        .unwrap();
}

#[test]
fn primitives_work_in_durable_session_and_live_only_apis_fail_cleanly() {
    let rt = Runtime::make().globals(|_| {
        let inspect = HostFunction::direct(|ctx, args| {
            // Live-only APIs behave cleanly outside LiveSession:
            assert!(ctx.root(args.get(0)).is_none());
            assert!(ctx.local_fn("nope", |_, _| Ok(Val::undefined())).is_err());
            assert!(ctx.with_data::<u32, _>(|v| *v).is_none());

            // Shared primitives work identically in durable Session!
            let obj = args.get(0);
            assert!(ctx.is_frozen(obj));
            let oid = ctx.object_id(obj).expect("object_id works in Session");
            assert_eq!(ctx.object_id(obj), Some(oid));

            let mut sum = 0.0;
            ctx.for_each_own(obj, |_, v| {
                if let Some(n) = v.as_f64() {
                    sum += n;
                }
                Ok(())
            })?;
            let bytes = ctx.new_bytes(&[1, 2, 3]);
            assert_eq!(ctx.bytes(bytes), Some(&[1u8, 2, 3][..]));
            assert!(!ctx.is_fatal());
            assert_eq!(ctx.format_val(Val::num(sum)), "6");
            Ok(Val::num(sum))
        });
        vec![("inspect", HostValue::Function(inspect))]
    });

    let (mut durable, started) = rt.session(
        "return { run() { return inspect(Object.freeze({ a: 1, b: 2, c: 3 })); } };",
        &ProgramOptions::new(),
    );
    assert!(started.result.is_ok());
    let out = durable.call("run", &[]);
    assert_eq!(out.json().unwrap(), serde_json::json!(6));
}

#[test]
fn heap_bytes_shrinks_after_collect_garbage() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // Allocate a large graph pinned via a Root.
    let big_root = session
        .enter(|ctx| {
            let big = ctx
                .eval_module(
                    "const arr = []; for (let i = 0; i < 2000; i++) arr.push({ i, text: 'payload_' + i + '_' + 'x'.repeat(32) }); return arr;",
                    "big.js",
                )
                .unwrap();
            ctx.root(big).unwrap()
        })
        .unwrap();

    let before = session.heap_bytes();
    assert!(before > 100_000, "expected large live heap, got {before}");

    // Unroot and collect garbage -> live heap bytes must shrink substantially.
    session.unroot(&[big_root]);
    session.collect_garbage();

    let after = session.heap_bytes();
    assert!(
        after < before / 2,
        "expected heap_bytes to shrink after collect_garbage: before={before}, after={after}"
    );
}

#[test]
fn eval_compiled_multi_module_stacks_in_live_session() {
    let rt = Runtime::make();
    let mod_b = rt
        .compile_module(
            r#"
            function explode() {
                throw new Error("boom in b");
            }
            return { explode };
            "#,
            "mod_b.js",
        )
        .unwrap();
    let mod_a = rt
        .compile_module(
            r#"
            function invoke() {
                return __modB.explode();
            }
            return { invoke };
            "#,
            "mod_a.js",
        )
        .unwrap();

    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // Install mod_b via LiveSession::enter + set_global, then load mod_a via eval_compiled.
    session
        .enter(|ctx| {
            let b = ctx.eval_compiled(&mod_b).unwrap();
            ctx.set_global("__modB", b).unwrap();
        })
        .unwrap();

    let mod_a_runner = rt
        .compile_module("return __modA.invoke();", "entry.js")
        .unwrap();

    session
        .enter(|ctx| {
            let a = ctx.eval_compiled(&mod_a).unwrap();
            ctx.set_global("__modA", a).unwrap();
        })
        .unwrap();

    let outcome = session.eval_compiled(&mod_a_runner);
    let diag = outcome.result.expect_err("expected thrown error");
    let msg = diag.message.to_string_lossy();
    assert!(msg.contains("boom in b"), "msg: {msg}");
    assert!(
        msg.contains("mod_b.js"),
        "expected mod_b.js frame in: {msg}"
    );
    assert!(
        msg.contains("mod_a.js"),
        "expected mod_a.js frame in: {msg}"
    );
    assert!(
        msg.contains("entry.js"),
        "expected entry.js frame in: {msg}"
    );
    // Normal thrown JS error must NOT leave LiveSession fatal!
    assert!(!session.is_fatal());

    // LiveSession::eval_module also works cleanly after a caught/reported module throw.
    let ok = session.eval_module("return 21 * 2;", "calc.js");
    assert_eq!(ok.json().unwrap(), serde_json::json!(42));
}

#[test]
fn live_session_startup_errors_return_err() {
    let rt = Runtime::make();
    let parse_err = rt
        .live_session("return {", &ProgramOptions::new())
        .err()
        .expect("parse error should return Err");
    assert_eq!(parse_err.kind, DiagnosticKind::ParseError);

    let throw_err = rt
        .live_session("throw new Error('startup fail');", &ProgramOptions::new())
        .err()
        .expect("top-level throw should return Err");
    assert_eq!(throw_err.kind, DiagnosticKind::ExecutionFailure);
    assert!(throw_err.message.to_string_lossy().contains("startup fail"));
}

#[test]
fn format_val_handles_cyclic_error_long_strings_and_empty_sparse_arrays() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            // Cyclic Error: E.prototype.name = e must NOT stack-overflow format_val!
            let cyc_err = ctx
                .eval_module(
                    r#"
                    class E extends Error {}
                    const e = new E("boom");
                    E.prototype.name = e;
                    return e;
                    "#,
                    "cyclic_err.js",
                )
                .unwrap();
            let formatted = ctx.format_val(cyc_err);
            assert!(
                formatted.contains("[Circular]") && formatted.contains("boom"),
                "unexpected cyclic error formatting: {formatted}"
            );

            // Cyclic Error via message property as well.
            let cyc_msg = ctx
                .eval_module(
                    r#"
                    class E2 extends Error {}
                    const e = new E2();
                    E2.prototype.message = e;
                    return e;
                    "#,
                    "cyclic_msg.js",
                )
                .unwrap();
            let formatted_msg = ctx.format_val(cyc_msg);
            assert!(
                formatted_msg.contains("[Circular]"),
                "unexpected cyclic message formatting: {formatted_msg}"
            );

            // Truncated long string closes quotes cleanly when nested, and bounds top-level strings.
            let huge = ctx
                .eval_module(
                    r#"
                    const s = "a".repeat(10000);
                    return { s, nested: [s] };
                    "#,
                    "huge_str.js",
                )
                .unwrap();
            let s_val = ctx.get(huge, "s").unwrap();
            let top = ctx.format_val(s_val);
            assert!(
                top.len() <= 4100 && top.ends_with("..."),
                "top len={}",
                top.len()
            );

            let nested_val = ctx.get(huge, "nested").unwrap();
            let nested = ctx.format_val(nested_val);
            assert!(nested.len() <= 4120, "nested len={}", nested.len());
            assert!(
                nested.contains("...\""),
                "nested should close truncated string: {nested}"
            );

            // Sparse array with empty dense prefix should format as `[...]` rather than `[, ...]`.
            let sparse = ctx
                .eval_module("const a = []; a[20_000_000] = 1; return a;", "sparse.js")
                .unwrap();
            let sparse_fmt = ctx.format_val(sparse);
            assert_eq!(sparse_fmt, "[...]");
        })
        .unwrap();
}

#[test]
fn globals_preserve_custom_entries_across_lazy_builtins_host_overrides_and_compiled_slots() {
    let rt = Runtime::make().globals(|_| {
        let custom_console =
            HostValue::Object(vec![("tag".into(), HostValue::from("from-runtime-host"))]);
        let host_val = HostValue::from("runtime-override");
        vec![("console", custom_console), ("hostThing", host_val)]
    });
    let mut s_compiled = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let reader_mod = rt
        .compile_module(
            "return () => typeof preboundGlobal === 'undefined' ? 'missing' : preboundGlobal;",
            "reader.js",
        )
        .unwrap();

    s_compiled
        .enter(|ctx| {
            // 1. set_global("Buffer", 1) + new_bytes + get_global("Buffer") === 1
            ctx.set_global("Buffer", Val::num(1.0)).unwrap();
            let b = ctx.new_bytes(&[7, 8, 9]);
            assert_eq!(ctx.bytes(b), Some(&[7u8, 8, 9][..]));
            let buf = ctx.get_global("Buffer").unwrap();
            assert_eq!(buf.as_f64(), Some(1.0));

            // 2. set_global("Map", custom) + get_global("Set") preserves custom Map!
            let custom_map = ctx.object();
            ctx.set(custom_map, "custom", Val::bool(true)).unwrap();
            ctx.set_global("Map", custom_map).unwrap();
            let set_ctor = ctx.get_global("Set").unwrap();
            assert_eq!(ctx.type_of(set_ctor), "function");
            let map_after = ctx.get_global("Map").unwrap();
            assert_eq!(ctx.get(map_after, "custom").unwrap().as_bool(), Some(true));

            // 3. get_global("console") resolves runtime host override of base built-in!
            let host_console = ctx.get_global("console").unwrap();
            let tag = ctx.get(host_console, "tag").unwrap();
            assert_eq!(ctx.text(tag).as_deref(), Some("from-runtime-host"));

            // 4. set_global("hostThing", ...) is NOT clobbered by a subsequent eval_module!
            let custom_host = ctx.string("from-set-global");
            ctx.set_global("hostThing", custom_host).unwrap();
            let seen_in_mod = ctx
                .eval_module("return hostThing;", "check_host.js")
                .unwrap();
            assert_eq!(ctx.text(seen_in_mod).as_deref(), Some("from-set-global"));

            // 5. set_global updates an ALREADY-COMPILED global slot!
            let reader = ctx.eval_compiled(&reader_mod).unwrap();
            let before = ctx.call(reader, Val::undefined(), &[]).unwrap();
            assert_eq!(ctx.text(before).as_deref(), Some("missing"));
            let updated = ctx.string("live-updated");
            ctx.set_global("preboundGlobal", updated).unwrap();
            let after = ctx.call(reader, Val::undefined(), &[]).unwrap();
            assert_eq!(ctx.text(after).as_deref(), Some("live-updated"));
        })
        .unwrap();
}

#[test]
fn for_each_own_rechecks_own_enumerability_after_getter_mutation() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            let obj = ctx
                .eval_module(
                    r#"
                    const proto = { deletedKey: "FROM_PROTO", hiddenKey: "FROM_PROTO" };
                    const o = Object.create(proto);
                    Object.defineProperty(o, "first", {
                        enumerable: true,
                        get() {
                            delete this.deletedKey;
                            Object.defineProperty(this, "hiddenKey", { enumerable: false });
                            return "firstVal";
                        },
                    });
                    o.deletedKey = "ownDeleted";
                    o.hiddenKey = "ownHidden";
                    o.kept = "ownKept";
                    return o;
                    "#,
                    "getter_mut.js",
                )
                .unwrap();

            let mut raw = Vec::new();
            ctx.for_each_own(obj, |k, v| {
                raw.push((k.to_owned(), v));
                Ok(())
            })
            .unwrap();
            let visited: Vec<(String, String)> = raw
                .into_iter()
                .map(|(k, v)| (k, ctx.format_val(v)))
                .collect();
            assert_eq!(
                visited,
                vec![
                    ("first".to_owned(), "firstVal".to_owned()),
                    ("kept".to_owned(), "ownKept".to_owned()),
                ]
            );
        })
        .unwrap();
}

#[test]
fn take_logs_and_take_unhandled_rejections_drain_and_release_gc_roots() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            let _ = ctx
                .eval_module(
                    r#"
                    console.log("frame", 1);
                    console.warn("careful");
                    const big = [];
                    for (let i = 0; i < 1500; i++) {
                        big.push({ i, pad: "payload_" + i + "_" + "z".repeat(32) });
                    }
                    Promise.reject({ label: "unhandled-big", big });
                    "#,
                    "logs_rej.js",
                )
                .unwrap();
        })
        .unwrap();

    // Logs drain cleanly and do not repeat.
    let logs = session.take_logs();
    assert_eq!(logs, vec!["frame 1", "[warn] careful"]);
    assert!(session.take_logs().is_empty());

    // While queued in vm.host.unhandled, the rejected payload stays pinned across GC.
    session.collect_garbage();
    let before = session.heap_bytes();
    assert!(
        before > 80_000,
        "expected rejected payload pinned, got {before}"
    );

    // Draining unhandled rejections returns formatted reasons and frees the GC root!
    let rejections = session.take_unhandled_rejections();
    assert_eq!(rejections.len(), 1);
    assert!(
        rejections[0].contains("unhandled-big"),
        "unexpected rejection format: {}",
        rejections[0]
    );
    assert!(session.take_unhandled_rejections().is_empty());

    session.collect_garbage();
    let after = session.heap_bytes();
    assert!(
        after < before / 2,
        "expected heap_bytes to drop after draining unhandled rejections: before={before}, after={after}"
    );
}

#[test]
fn host_panic_inside_enter_poisons_session_cleanly() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(500),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // A panic in the host closure comes back as a diagnostic instead of unwinding into the host.
    let err = session
        .enter(|_ctx| {
            panic!("intentional host panic");
        })
        .unwrap_err();
    assert!(
        session.is_fatal(),
        "panic inside enter must poison LiveSession"
    );
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        err.message.to_string_lossy().contains("panicked"),
        "unexpected fatal msg: {}",
        err.message
    );

    let mut ran = false;
    let err = session
        .enter(|_| {
            ran = true;
        })
        .unwrap_err();
    assert!(!ran);
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        err.message.to_string_lossy().contains("panicked"),
        "unexpected fatal msg: {}",
        err.message
    );
}

#[test]
fn max_heap_bytes_enforced_on_rust_ctx_set_loops() {
    let rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(256 * 1024),
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    let err = session
        .enter(|ctx| {
            let obj = ctx.object();
            ctx.set_global("grower", obj).unwrap();
            for i in 0..15_000 {
                let key = format!("prop_{i}");
                if ctx.set(obj, &key, Val::num(i as f64)).is_err() {
                    break;
                }
            }
        })
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);
    assert!(session.is_fatal());
}

#[test]
fn local_and_direct_calls_across_arities_and_interleaved_sessions() {
    let rt = Runtime::make().globals(|_| {
        vec![(
            "sumDirect",
            HostValue::Function(HostFunction::direct(|_ctx, args| {
                let mut sum = args.this().as_f64().unwrap_or(0.0);
                for i in 0..args.len() {
                    sum += args.get(i).as_f64().unwrap_or(0.0);
                }
                Ok(Val::num(sum))
            })),
        )]
    });

    let mut s1 = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let mut s2 = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    s2.set_data(42usize);

    let reentrant_seen = Rc::new(Cell::new(0usize));
    let seen_on_drop = Rc::clone(&reentrant_seen);
    struct ReentrantDropGuard(Option<psychoscript::LiveSession>, Rc<Cell<usize>>);
    impl Drop for ReentrantDropGuard {
        fn drop(&mut self) {
            if let Some(other) = &self.0 {
                // Re-enters LIVE_STORES during unregister_live_store's drop of s1's store.
                let v = other.with_data::<usize, _>(|n| *n).unwrap_or(0);
                self.1.set(v);
            }
        }
    }

    // Register local_fn on both sessions and alternate calls (cache hit + cache miss).
    for (sess, bias) in [(&mut s1, 100.0), (&mut s2, 200.0)] {
        sess.enter(|ctx| {
            let f = ctx
                .local_fn("sumLocal", move |_ctx, args| {
                    let mut sum = bias + args.this().as_f64().unwrap_or(0.0);
                    for i in 0..args.len() {
                        sum += args.get(i).as_f64().unwrap_or(0.0);
                    }
                    Ok(Val::num(sum))
                })
                .unwrap();
            ctx.set_global("sumLocal", f).unwrap();
        })
        .unwrap();
    }

    // Exercise 0, 1, 4, 8 (stack fast path) and 9, 12 (arg_pool fallback) via direct bytecode Call.
    let script = r#"
        const check = (fn, bias) => {
            const a0 = fn();
            const a1 = fn(2);
            const a4 = fn(2, 3, 4, 5);
            const a8 = fn(2, 3, 4, 5, 6, 7, 8, 9);
            const a9 = fn(2, 3, 4, 5, 6, 7, 8, 9, 10);
            const a12 = fn(2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13);
            const withThis = fn.call(1, 2, 3);
            return a0 === bias
                && a1 === bias + 2
                && a4 === bias + 14
                && a8 === bias + 44
                && a9 === bias + 54
                && a12 === bias + 90
                && withThis === bias + 6;
        };
        return check(sumDirect, 0) && check(sumLocal, BIAS);
    "#;
    let run_check = |sess: &mut psychoscript::LiveSession, bias: i32| {
        let code = script.replace("BIAS", &bias.to_string());
        let ok = sess
            .enter(|ctx| ctx.eval_module(&code, "arity.js").unwrap().as_bool())
            .unwrap();
        assert_eq!(ok, Some(true));
    };
    run_check(&mut s1, 100);
    run_check(&mut s2, 200);
    run_check(&mut s1, 100);

    // Drop s1 while its store owns s2 inside a Drop impl that re-enters LIVE_STORES.
    s1.set_data(ReentrantDropGuard(Some(s2), seen_on_drop));
    drop(s1);
    assert_eq!(reentrant_seen.get(), 42);
}

#[test]
fn host_ctx_array_push_fast_and_fallback_and_gc_stress() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // 1. Dense writable array fast path + non-array returns Ok(false).
    session
        .enter(|ctx| {
            let arr = ctx.array(&[]);
            assert!(ctx.array_push(arr, Val::num(10.0)).unwrap());
            let s = ctx.string("hello");
            assert!(ctx.array_push(arr, s).unwrap());
            let obj = ctx.object();
            ctx.set(obj, "k", Val::num(42.0)).unwrap();
            assert!(ctx.array_push(arr, obj).unwrap());

            assert_eq!(ctx.get(arr, "length").unwrap().as_f64(), Some(3.0));
            assert_eq!(ctx.get_index(arr, 0).unwrap().as_f64(), Some(10.0));
            let item1 = ctx.get_index(arr, 1).unwrap();
            assert_eq!(
                ctx.with_str(item1, |s| s.to_owned()),
                Some("hello".to_owned())
            );
            let item2 = ctx.get_index(arr, 2).unwrap();
            assert_eq!(ctx.get(item2, "k").unwrap().as_f64(), Some(42.0));

            // Non-arrays return Ok(false).
            assert!(!ctx.array_push(Val::undefined(), Val::num(1.0)).unwrap());
            assert!(!ctx.array_push(Val::num(1.0), Val::num(1.0)).unwrap());
            assert!(!ctx.array_push(s, Val::num(1.0)).unwrap());
            assert!(!ctx.array_push(obj, Val::num(1.0)).unwrap());

            // Circular reference rejected.
            assert!(ctx.array_push(arr, arr).is_err());
            let wrapper = ctx.object();
            ctx.set(wrapper, "inner", arr).unwrap();
            assert!(ctx.array_push(arr, wrapper).is_err());
            assert_eq!(ctx.get(arr, "length").unwrap().as_f64(), Some(3.0));
        })
        .unwrap();

    // 2. Frozen / sealed / non-extensible / sparse fallback.
    session
        .enter(|ctx| {
            let frozen = ctx
                .eval_module("return Object.freeze([1, 2]);", "f.js")
                .unwrap();
            let sealed = ctx
                .eval_module("return Object.seal([1, 2]);", "s.js")
                .unwrap();
            let non_ext = ctx
                .eval_module("return Object.preventExtensions([1, 2]);", "ne.js")
                .unwrap();
            let sparse = ctx
                .eval_module("const a = []; a[20000000] = 9; return a;", "sp.js")
                .unwrap();

            for locked in [frozen, sealed, non_ext] {
                let err = ctx.array_push(locked, Val::num(3.0)).unwrap_err();
                let msg = ctx.format_val(err);
                assert!(msg.contains("TypeError"), "expected TypeError, got {msg}");
                assert_eq!(ctx.get(locked, "length").unwrap().as_f64(), Some(2.0));
            }

            // Sparse array falls back cleanly and pushes at index 20000001.
            assert!(ctx.array_push(sparse, Val::num(77.0)).unwrap());
            assert_eq!(
                ctx.get(sparse, "length").unwrap().as_f64(),
                Some(20_000_002.0)
            );
            assert_eq!(
                ctx.get_index(sparse, 20_000_001).unwrap().as_f64(),
                Some(77.0)
            );
        })
        .unwrap();

    // 3. GC stress: push objects and strings across incremental GC cycles.
    let arr_root = session
        .enter(|ctx| {
            let arr = ctx.array(&[]);
            ctx.root(arr).unwrap()
        })
        .unwrap();
    for round in 0..20 {
        session
            .enter(|ctx| {
                let arr = ctx.get_root(arr_root).unwrap();
                for j in 0..100 {
                    let idx = round * 100 + j;
                    let item = ctx.object();
                    let label = ctx.string(&format!("item-{idx}"));
                    ctx.set(item, "id", Val::num(idx as f64)).unwrap();
                    ctx.set(item, "label", label).unwrap();
                    assert!(ctx.array_push(arr, item).unwrap());
                }
            })
            .unwrap();
        session.gc_step();
    }
    session.collect_garbage();
    session
        .enter(|ctx| {
            let arr = ctx.get_root(arr_root).unwrap();
            assert_eq!(ctx.get(arr, "length").unwrap().as_f64(), Some(2000.0));
            for check in [0u32, 999, 1999] {
                let item = ctx.get_index(arr, check).unwrap();
                assert_eq!(ctx.get(item, "id").unwrap().as_f64(), Some(check as f64));
                let label = ctx.get(item, "label").unwrap();
                assert_eq!(
                    ctx.with_str(label, |s| s.to_owned()),
                    Some(format!("item-{check}"))
                );
            }
        })
        .unwrap();
}

#[test]
fn host_ctx_with_str_variants() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            // ASCII
            let ascii = ctx.string("hello-world");
            assert_eq!(ctx.with_str(ascii, |s| s.len()), Some(11));
            assert_eq!(
                ctx.with_str(ascii, |s| s.to_owned()),
                Some("hello-world".to_owned())
            );

            // Multi-byte UTF-8
            let utf8 = ctx.string("héllo 🌍 日本語");
            assert_eq!(
                ctx.with_str(utf8, |s| s.to_owned()),
                Some("héllo 🌍 日本語".to_owned())
            );

            // Builder / concatenated string
            let built = ctx
                .eval_module(r#"return "a".repeat(80) + "b".repeat(80);"#, "b.js")
                .unwrap();
            let expected = format!("{}{}", "a".repeat(80), "b".repeat(80));
            assert_eq!(ctx.with_str(built, |s| s.to_owned()), Some(expected));

            // Lone surrogate converts lossily to U+FFFD (matching HostCtx::text)
            let lone = ctx
                .eval_module(r#"return "x" + "\uD800" + "y";"#, "lone.js")
                .unwrap();
            assert_eq!(
                ctx.with_str(lone, |s| s.to_owned()),
                Some("x\u{FFFD}y".to_owned())
            );

            // Non-character U+10FFFF (carrier MARK) round-trips intact
            let mark = ctx.string("a\u{10FFFF}b");
            assert_eq!(
                ctx.with_str(mark, |s| s.to_owned()),
                Some("a\u{10FFFF}b".to_owned())
            );

            // Non-strings return None
            let obj = ctx.object();
            assert_eq!(ctx.with_str(Val::undefined(), |s| s.len()), None);
            assert_eq!(ctx.with_str(Val::null(), |s| s.len()), None);
            assert_eq!(ctx.with_str(Val::num(42.0), |s| s.len()), None);
            assert_eq!(ctx.with_str(Val::bool(true), |s| s.len()), None);
            assert_eq!(ctx.with_str(obj, |s| s.len()), None);
        })
        .unwrap();
}

#[test]
fn host_ctx_freeze_parity_with_js_object_freeze() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            // Primitives return false
            assert!(!ctx.freeze(Val::undefined()));
            assert!(!ctx.freeze(Val::null()));
            assert!(!ctx.freeze(Val::bool(true)));
            assert!(!ctx.freeze(Val::num(7.0)));
            let s = ctx.string("hi");
            assert!(!ctx.freeze(s));

            // Plain object
            let obj = ctx.object();
            ctx.set(obj, "x", Val::num(1.0)).unwrap();
            assert!(!ctx.is_frozen(obj));
            assert!(ctx.freeze(obj));
            assert!(ctx.is_frozen(obj));

            // Array
            let arr = ctx.array(&[Val::num(1.0), Val::num(2.0)]);
            assert!(ctx.freeze(arr));
            assert!(ctx.is_frozen(arr));

            ctx.set_global("frozenObj", obj).unwrap();
            ctx.set_global("frozenArr", arr).unwrap();

            let ok = ctx
                .eval_module(
                    r#"
                    "use strict";
                    if (!Object.isFrozen(frozenObj)) return "not frozen";
                    if (!Object.isSealed(frozenObj)) return "not sealed";
                    if (Object.isExtensible(frozenObj)) return "still extensible";
                    const desc = Object.getOwnPropertyDescriptor(frozenObj, "x");
                    if (desc.writable !== false || desc.configurable !== false) return "bad desc";
                    let threwWrite = false;
                    try { frozenObj.x = 2; } catch (e) { threwWrite = e instanceof TypeError; }
                    let threwAdd = false;
                    try { frozenObj.y = 3; } catch (e) { threwAdd = e instanceof TypeError; }
                    let threwDel = false;
                    try { delete frozenObj.x; } catch (e) { threwDel = e instanceof TypeError; }
                    let threwPush = false;
                    try { frozenArr.push(3); } catch (e) { threwPush = e instanceof TypeError; }
                    if (!threwWrite || !threwAdd || !threwDel || !threwPush) return "did not throw";
                    return frozenObj.x === 1 && frozenArr.length === 2 ? "ok" : "mutated";
                    "#,
                    "freeze_check.js",
                )
                .unwrap();
            assert_eq!(ctx.with_str(ok, |s| s.to_owned()), Some("ok".to_owned()));
        })
        .unwrap();
}

#[test]
fn host_ctx_call_arity_stack_and_heap_args() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    session
        .enter(|ctx| {
            let sum_fn = ctx
                .eval_module(
                    r#"
                    return function(...xs) {
                        let s = typeof this === "number" ? this : 0;
                        for (const x of xs) s += x;
                        return s;
                    };
                    "#,
                    "sum.js",
                )
                .unwrap();

            // 0 args
            assert_eq!(
                ctx.call(sum_fn, Val::undefined(), &[]).unwrap().as_f64(),
                Some(0.0)
            );
            // 1 arg + this
            assert_eq!(
                ctx.call(sum_fn, Val::num(100.0), &[Val::num(5.0)])
                    .unwrap()
                    .as_f64(),
                Some(105.0)
            );
            // 8 args (max stack fast path)
            let args8: Vec<Val<'_>> = (1..=8).map(|i| Val::num(i as f64)).collect();
            assert_eq!(
                ctx.call(sum_fn, Val::undefined(), &args8).unwrap().as_f64(),
                Some(36.0)
            );
            // 12 args (heap fallback)
            let args12: Vec<Val<'_>> = (1..=12).map(|i| Val::num(i as f64)).collect();
            assert_eq!(
                ctx.call(sum_fn, Val::num(10.0), &args12).unwrap().as_f64(),
                Some(88.0)
            );
        })
        .unwrap();
}

#[test]
fn live_session_enter_repeated_10k_with_cpu_and_slice() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(1000),
        slice_ms: Some(200),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let inc_root = session
        .enter(|ctx| {
            let f = ctx
                .eval_module("let n = 0; return (d) => { n += d; return n; };", "inc.js")
                .unwrap();
            ctx.root(f).unwrap()
        })
        .unwrap();

    let mut last = 0.0;
    for _ in 0..10_000 {
        last = session
            .enter(|ctx| {
                let f = ctx.get_root(inc_root).unwrap();
                ctx.call(f, Val::undefined(), &[Val::num(1.0)])
                    .unwrap()
                    .as_f64()
                    .unwrap()
            })
            .unwrap();
    }
    assert_eq!(last, 10_000.0);
    assert!(!session.is_fatal());
}

#[test]
fn load_module_fast_path_preserves_custom_and_host_globals() {
    let rt = Runtime::make().globals(|_| {
        [
            ("hostVal", HostValue::Number(123.0)),
            ("Map", HostValue::String("host-map".into())),
        ]
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    let mod_custom = rt
        .compile_module("return [typeof customGlobal, hostVal, Map];", "m1.js")
        .unwrap();
    let mod_lazy = rt
        .compile_module(
            "const r = new RegExp('a'); return [r.test('a'), customGlobal, hostVal, Map];",
            "m2.js",
        )
        .unwrap();

    session
        .enter(|ctx| {
            let custom = ctx.string("kept");
            ctx.set_global("customGlobal", custom).unwrap();

            // First eval loads LAZY_COLLECTIONS (for Map); subsequent evals hit the fast path.
            let r1 = ctx.eval_compiled(&mod_custom).unwrap();
            let v = ctx.get_index(r1, 0).unwrap();
            assert_eq!(ctx.with_str(v, |s| s.to_owned()), Some("string".to_owned()));
            assert_eq!(ctx.get_index(r1, 1).unwrap().as_f64(), Some(123.0));
            let v = ctx.get_index(r1, 2).unwrap();
            assert_eq!(
                ctx.with_str(v, |s| s.to_owned()),
                Some("host-map".to_owned())
            );

            // Second load of mod_custom takes the fast path (all lazy groups loaded)
            let r1b = ctx.eval_compiled(&mod_custom).unwrap();
            assert_eq!(ctx.get_index(r1b, 1).unwrap().as_f64(), Some(123.0));
            let v = ctx.get_index(r1b, 2).unwrap();
            assert_eq!(
                ctx.with_str(v, |s| s.to_owned()),
                Some("host-map".to_owned())
            );

            // Slow path (RegExp triggers LAZY_REGEXP) still preserves customGlobal and host Map
            let r2 = ctx.eval_compiled(&mod_lazy).unwrap();
            assert_eq!(ctx.get_index(r2, 0).unwrap().as_bool(), Some(true));
            let v = ctx.get_index(r2, 1).unwrap();
            assert_eq!(ctx.with_str(v, |s| s.to_owned()), Some("kept".to_owned()));
            assert_eq!(ctx.get_index(r2, 2).unwrap().as_f64(), Some(123.0));
            let v = ctx.get_index(r2, 3).unwrap();
            assert_eq!(
                ctx.with_str(v, |s| s.to_owned()),
                Some("host-map".to_owned())
            );

            // Second load of mod_lazy takes the fast path
            let r2b = ctx.eval_compiled(&mod_lazy).unwrap();
            assert_eq!(ctx.get_index(r2b, 0).unwrap().as_bool(), Some(true));
            let v = ctx.get_index(r2b, 1).unwrap();
            assert_eq!(ctx.with_str(v, |s| s.to_owned()), Some("kept".to_owned()));
        })
        .unwrap();
}

#[test]
fn host_ctx_freeze_rejects_typed_array_and_namespace_and_sparse_push_checks_fault() {
    let rt = Runtime::make().globals(|_| {
        [(
            "ns",
            HostValue::from(psychoscript::Namespace::new(
                |_| Ok(vec!["ping".into()]),
                |path| -> psychoscript::Resolved {
                    if path.len() == 1 && path[0] == "ping" {
                        HostFunction::new(|_, _| Ok(HostValue::from("pong"))).into()
                    } else {
                        psychoscript::Failure::missing("not found").into()
                    }
                },
            )),
        )]
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // 1. Non-empty typed array and namespace return false from ctx.freeze without mutating flags.
    session
        .enter(|ctx| {
            let u8arr = ctx.new_bytes(&[1, 2, 3]);
            assert!(!ctx.freeze(u8arr));
            assert!(!ctx.is_frozen(u8arr));
            ctx.set_global("u8arr", u8arr).unwrap();
            let js_frozen = ctx
                .eval_module("return Object.isFrozen(u8arr);", "check_u8.js")
                .unwrap();
            assert_eq!(js_frozen.as_bool(), Some(false));

            // Empty typed array and ArrayBuffer remain freezable.
            let empty_u8 = ctx.new_bytes(&[]);
            assert!(ctx.freeze(empty_u8));
            assert!(ctx.is_frozen(empty_u8));

            let ns = ctx.get_global("ns").unwrap();
            assert!(!ctx.freeze(ns));
        })
        .unwrap();

    // 2. Sparse array_push hitting an inherited prototype setter returns Err and does not
    // leak `vm.reads.fault` into subsequent native calls.
    session
        .enter(|ctx| {
            let sparse = ctx
                .eval_module(
                    r#"
                    Object.defineProperty(Object.prototype, "20000001", {
                        configurable: true,
                        set(_v) {},
                    });
                    const a = [];
                    a[20000000] = 9;
                    return a;
                    "#,
                    "sparse_setter.js",
                )
                .unwrap();

            let err = ctx.array_push(sparse, Val::num(77.0)).unwrap_err();
            let msg = ctx.format_val(err);
            assert!(
                msg.contains("TypeError") && msg.contains("20000001"),
                "expected TypeError for inherited setter on sparse push, got {msg}"
            );

            // Verify reads.fault was cleared and subsequent native calls work cleanly.
            let after = ctx
                .eval_module(
                    r#"
                    delete Object.prototype["20000001"];
                    const b = [1, 2];
                    b.push(3);
                    return b.length + Object.keys({ a: 1, b: 2 }).length;
                    "#,
                    "after_sparse_fault.js",
                )
                .unwrap();
            assert_eq!(after.as_f64(), Some(5.0));
        })
        .unwrap();
}

#[test]
fn live_session_thread_cpu_slice_only_runs_local_fn_and_enforces_slice() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: None,
        slice_ms: Some(40),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let render_root = session
        .enter(|ctx| {
            let bump = ctx
                .local_fn("bump", |_ctx, args| {
                    let x = args.get(0).as_f64().unwrap_or(0.0);
                    Ok(Val::num(x + 1.0))
                })
                .unwrap();
            ctx.set_global("bump", bump).unwrap();
            let render = ctx
                .eval_module(
                    "return function render(seed) { let s = seed; for (let i = 0; i < 100; i++) s = bump(s); return s; };",
                    "render.js",
                )
                .unwrap();
            ctx.root(render).unwrap()
        })
        .unwrap();

    for i in 0..20 {
        let out = session
            .enter(|ctx| {
                let render = ctx.get_root(render_root).unwrap();
                ctx.call(render, Val::undefined(), &[Val::num(i as f64)])
                    .unwrap()
                    .as_f64()
                    .unwrap()
            })
            .unwrap();
        assert_eq!(out, (i + 100) as f64);
    }
    assert!(!session.is_fatal());

    let err = session
        .enter(|ctx| {
            let _ = ctx.eval_module("while (true) {}", "spin.js");
        })
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::SliceExceeded);
    assert!(session.is_fatal());
}

#[test]
fn live_session_thread_cpu_slice_excludes_host_sleep_before_and_after_arming() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: None,
        slice_ms: Some(40),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    let run_root = session
        .enter(|ctx| {
            let nap = ctx
                .local_fn("nap", |_ctx, args| {
                    let ms = args.get(0).as_f64().unwrap_or(0.0) as u64;
                    std::thread::sleep(Duration::from_millis(ms));
                    Ok(Val::num(1.0))
                })
                .unwrap();
            ctx.set_global("nap", nap).unwrap();
            let run = ctx
                .eval_module(
                    r#"
                    return function run() {
                        // First call runs before SLICE_SLACK arms the thread-CPU clock.
                        let sum = nap(80);
                        // Cross FUEL so check_time()/slice_over() runs and arms CpuMeter.
                        for (let i = 0; i < 25_000; i++) sum += i & 1;
                        // Second call runs after CpuMeter is armed and must also be excluded.
                        sum += nap(80);
                        for (let i = 0; i < 25_000; i++) sum += i & 1;
                        return sum;
                    };
                    "#,
                    "sleep_slice.js",
                )
                .unwrap();
            ctx.root(run).unwrap()
        })
        .unwrap();

    let out = session
        .enter(|ctx| {
            let run = ctx.get_root(run_root).unwrap();
            ctx.call(run, Val::undefined(), &[])
                .unwrap()
                .as_f64()
                .unwrap()
        })
        .expect("host sleeps longer than slice_ms must not trigger SliceExceeded");
    assert_eq!(out, 25_002.0);
    assert!(!session.is_fatal());
}

#[test]
fn live_session_thread_cpu_slice_excludes_host_work_between_calls_after_arming() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: None,
        slice_ms: Some(80),
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    let (arm_root, tick_root, get_micro_root) = session
        .enter(|ctx| {
            let nap = ctx
                .local_fn("nap", |_ctx, args| {
                    let ms = args.get(0).as_f64().unwrap_or(0.0) as u64;
                    std::thread::sleep(Duration::from_millis(ms));
                    Ok(Val::undefined())
                })
                .unwrap();
            ctx.set_global("nap", nap).unwrap();
            let arm = ctx
                .eval_module(
                    r#"
                    return function arm() {
                        // Pass slice_ms / SLICE_SLACK (5 ms) then cross FUEL to arm CpuMeter.
                        nap(15);
                        let s = 0;
                        for (let i = 0; i < 25_000; i++) s += i & 1;
                        return s;
                    };
                    "#,
                    "arm.js",
                )
                .unwrap();
            let api = ctx
                .eval_module(
                    r#"
                    let micro = 0;
                    return {
                        tick() {
                            let s = 0;
                            for (let i = 0; i < 25_000; i++) s += i & 1;
                            Promise.resolve().then(() => {
                                let m = 0;
                                for (let i = 0; i < 25_000; i++) m += i & 1;
                                micro = m;
                            });
                            return s;
                        },
                        micro() {
                            return micro;
                        },
                    };
                    "#,
                    "tick.js",
                )
                .unwrap();
            let tick = ctx.get(api, "tick").unwrap();
            let get_micro = ctx.get(api, "micro").unwrap();
            (
                ctx.root(arm).unwrap(),
                ctx.root(tick).unwrap(),
                ctx.root(get_micro).unwrap(),
            )
        })
        .unwrap();

    let (a, b) = session
        .enter(|ctx| {
            let arm = ctx.get_root(arm_root).unwrap();
            let tick = ctx.get_root(tick_root).unwrap();
            let a = ctx
                .call(arm, Val::undefined(), &[])
                .unwrap()
                .as_f64()
                .unwrap();

            // CpuMeter armed mid-call; HostCtx::call must have refreshed `self.span` so both
            // sleeping and spinning CPU in Rust before the next call are excluded from the slice.
            std::thread::sleep(Duration::from_millis(100));
            let spin_start = std::time::Instant::now();
            let mut acc = 0u64;
            while spin_start.elapsed() < Duration::from_millis(110) {
                acc = std::hint::black_box(acc.wrapping_mul(31).wrapping_add(7));
            }
            let _ = std::hint::black_box(acc);

            let b = ctx
                .call(tick, Val::undefined(), &[])
                .unwrap()
                .as_f64()
                .unwrap();

            // Sleep again before returning so `end_host_span` before `drain_jobs` is also covered.
            std::thread::sleep(Duration::from_millis(100));
            (a, b)
        })
        .expect("host sleep and CPU spin between ctx.call invocations must be excluded");

    assert_eq!(a, 12_500.0);
    assert_eq!(b, 12_500.0);
    let micro = session
        .enter(|ctx| {
            let get_micro = ctx.get_root(get_micro_root).unwrap();
            ctx.call(get_micro, Val::undefined(), &[])
                .unwrap()
                .as_f64()
                .unwrap()
        })
        .unwrap();
    assert_eq!(micro, 12_500.0);
    assert!(!session.is_fatal());

    let err = session
        .enter(|ctx| {
            let _ = ctx.eval_module("while (true) {}", "spin_after.js");
        })
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::SliceExceeded);
    assert!(session.is_fatal());
}

#[test]
fn live_session_thread_cpu_timeout_and_eval_after_enter() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: Some(40),
        slice_ms: None,
        clock: Clock::ThreadCpu,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    for i in 0..20 {
        let v = session.enter(|_| i).unwrap();
        assert_eq!(v, i);
    }

    let mod_out = session.eval_module("return 40 + 2;", "after_enter.js");
    assert_eq!(mod_out.json().unwrap(), serde_json::json!(42));

    let compiled = rt
        .compile_module("return 6 * 7;", "after_enter_compiled.js")
        .unwrap();
    let compiled_out = session.eval_compiled(&compiled);
    assert_eq!(compiled_out.json().unwrap(), serde_json::json!(42));

    let err = session
        .enter(|ctx| {
            let _ = ctx.eval_module("while (true) {}", "timeout_spin.js");
        })
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::TimeoutExceeded);
    assert!(session.is_fatal());
}

#[test]
fn enter_reclaims_transient_objects_and_local_fns_incrementally_without_collect_garbage() {
    let rt = Runtime::make();
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // Retain a ~40k-object scene graph via a Root without calling collect_garbage().
    let scene_len = 40_000usize;
    let scene_root = session
        .enter(|ctx| {
            let mut items = Vec::with_capacity(scene_len);
            for _ in 0..scene_len {
                items.push(ctx.object());
            }
            let arr = ctx.array(&items);
            ctx.root(arr).unwrap()
        })
        .unwrap();

    // Run 200 frame entries, each allocating 240 transient objects and 1 ephemeral local_fn closure
    // (staying below STEP=256 per entry so incremental idle steps drive reclamation).
    let frames = 200usize;
    let transient_per_frame = 240usize;
    let dropped = Rc::new(Cell::new(0usize));
    let mut prev_dropped = 0usize;
    let mut frames_with_drops = 0usize;
    let mut max_dropped_in_one_frame = 0usize;

    for frame in 0..frames {
        let guard = DropGuard(Rc::clone(&dropped));
        session
            .enter(|ctx| {
                let cb = ctx
                    .local_fn("frameTransient", move |_, args| {
                        let _keep = &guard;
                        Ok(args.get(0))
                    })
                    .unwrap();
                let res = ctx
                    .call(cb, Val::undefined(), &[Val::num(frame as f64)])
                    .unwrap();
                assert_eq!(res.as_f64(), Some(frame as f64));
                for _ in 0..transient_per_frame {
                    let _ = ctx.object();
                }
            })
            .unwrap();
        let now = dropped.get();
        let delta = now - prev_dropped;
        if delta > 0 {
            frames_with_drops += 1;
            max_dropped_in_one_frame = max_dropped_in_one_frame.max(delta);
            prev_dropped = now;
        }
    }

    let total_dropped = dropped.get();
    assert!(
        total_dropped >= 50,
        "expected incremental GC across enter() calls to reclaim dead local_fn closures without collect_garbage(), only dropped {total_dropped}/{frames}"
    );
    // Stop-the-world gc_idle() would drop an entire cycle's ~80+ closures in <= 2 frames.
    assert!(
        frames_with_drops >= 5 && max_dropped_in_one_frame < total_dropped / 2,
        "expected incremental sweeping across multiple enter() calls, got frames_with_drops={frames_with_drops}, max_in_one_frame={max_dropped_in_one_frame}, total_dropped={total_dropped}"
    );

    // Retained scene graph remains completely intact.
    session
        .enter(|ctx| {
            let arr = ctx.get_root(scene_root).expect("scene root must stay live");
            assert_eq!(
                ctx.get(arr, "length").unwrap().as_f64(),
                Some(scene_len as f64)
            );
        })
        .unwrap();
    session.unroot(&[scene_root]);
}

#[test]
fn enter_sustained_object_and_pure_rust_string_bursts_do_not_oom() {
    let rt = Runtime::make().limits(Limits {
        timeout_ms: None,
        ..Default::default()
    });
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();

    // 10,000 transient objects/frame * 300 frames = 3,000,000 (> MAX_OBJECTS = 2,000,000).
    for frame in 0..300 {
        session
            .enter(|ctx| {
                for _ in 0..10_000 {
                    let _ = ctx.object();
                }
            })
            .unwrap_or_else(|e| panic!("object burst OOM at frame {frame}: {}", e.message));
    }
    assert!(!session.is_fatal());

    // 10,000 pure-Rust ctx.string() calls/frame * 500 frames = 5,000,000 (> MAX_STRINGS = 4,000,000).
    for frame in 0..500 {
        session
            .enter(|ctx| {
                for _ in 0..10_000 {
                    let _ = ctx.string("transient_payload");
                }
            })
            .unwrap_or_else(|e| panic!("string burst OOM at frame {frame}: {}", e.message));
    }
    assert!(!session.is_fatal());
}
