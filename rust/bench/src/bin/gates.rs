//! The deterministic gates `perf/rust.bench.ts` holds every change to with strobe: one gate per invocation, so strobe
//! measures each one's CPU on its own. Each prints `gate <name>=<count>` lines, which the bench reports as exact
//! counters, and exits 1 when an absolute gate fails, so `strobe bench --check` fails with it.
//! Usage: gates <zero-alloc|no-leak|durable>
//!
//! - zero-alloc: hot paths allocate nothing per iteration. Each runs in its own fresh session at two iteration counts,
//!   and the allocations of the larger call must equal the smaller's: any difference is per-iteration allocation.
//! - no-leak: whole lifetimes (runs, durable sessions, save/restore, LiveSession thread-local stores) and repeated
//!   incremental GC cycles inside a long-lived session crossing `FIRST` (> 64k allocations) give back every byte.
//! - durable: a session saved to bytes and restored after each call answers identically (numbers and strings) to one
//!   that never stopped, and an in-flight idempotent async call suspended via `Program::suspend` / `to_bytes` /
//!   `from_bytes` / `Runtime::resume` produces the identical outcome; reports exact snapshot sizes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::future::Future;
use std::pin::Pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use psychoscript::{
    Data, Diagnostic, HostFunction, HostValue, Json, LiveSession, ProgramOptions, RunOutcome,
    Runtime, Session, Val, from_bytes, to_bytes,
};
use serde_json::json;

/// Counts every allocation and reallocation and the bytes live, for the whole process.
struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: forwards every call to `System` unchanged; the counters are atomics and allocate nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocs() -> u64 {
    ALLOCS.load(Ordering::Relaxed)
}

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

/// Hot paths that must not allocate per iteration: each runs in its own fresh `Session` so
/// earlier paths never shift heap-chunk growth onto later ones.
const HOT_PATHS: [(&str, &str); 6] = [
    (
        "numeric",
        "return { run(n) { let s = 0; for (let i = 0; i < n; i++) s = (s + i * 3) % 1000003; return s } };",
    ),
    (
        "property",
        "const point = { x: 1, y: 2 }; return { run(n) { for (let i = 0; i < n; i++) point.x = point.x + point.y; return point.x } };",
    ),
    (
        "closure",
        "let base = 1; const add = (a, b) => a + b + base; return { run(n) { let s = 0; for (let i = 0; i < n; i++) s = add(s, i); return s } };",
    ),
    (
        "array",
        "const slots = [0, 0, 0, 0]; return { run(n) { for (let i = 0; i < n; i++) slots[i & 3] += i; return slots[0] } };",
    ),
    (
        "typed",
        "const floats = new Float32Array(16); return { run(n) { let sum = 0; for (let i = 0; i < n; i++) { sum += floats[i & 15]; floats[i & 15] = i; } return sum } };",
    ),
    (
        "method",
        "class Counter { constructor() { this.n = 0 } inc() { this.n++ } } const counter = new Counter(); return { run(n) { for (let i = 0; i < n; i++) counter.inc(); return counter.n } };",
    ),
];

fn message(d: Diagnostic) -> String {
    d.message.to_string_lossy().into_owned()
}

fn call(session: &mut Session, name: &str, args: &[Json]) -> Result<Json, String> {
    let args: Vec<Data> = args.iter().cloned().map(Data::from).collect();
    match session.call(name, &args).result {
        Ok(v) => Ok(v.to_json()),
        Err(e) => Err(format!(
            "{name}: {}: {}",
            e.kind,
            e.message.to_string_lossy()
        )),
    }
}

/// Allocations of one session call.
fn counted(session: &mut Session, name: &str, n: u64) -> Result<u64, String> {
    let before = allocs();
    call(session, name, &[json!(n)])?;
    Ok(allocs() - before)
}

fn check_equal_allocs(name: &str, small: u64, large: u64, ok: &mut bool) {
    let diff = large.abs_diff(small);
    println!("gate allocs.{name}={diff}");
    if large != small {
        eprintln!(
            "zero-alloc: {name} allocated {large} times at 1M vs {small} at 1k (delta {:+})",
            large as i128 - small as i128
        );
        *ok = false;
    }
}

fn zero_alloc() -> Result<bool, String> {
    let rt = Runtime::make();
    let mut ok = true;

    for (name, code) in HOT_PATHS {
        let (mut session, started) = rt.session(code, &ProgramOptions::new());
        started.result.map_err(message)?;
        // Warm-up: lazy built-ins, inline caches and the call's own buffers settle first.
        for _ in 0..3 {
            counted(&mut session, "run", 1_000)?;
        }
        let small = counted(&mut session, "run", 1_000)?;
        let large = counted(&mut session, "run", 1_000_000)?;
        check_equal_allocs(name, small, large, &mut ok);
    }

    // LiveSession::enter + HostCtx::get_root + 0-arg HostCtx::call per iteration.
    {
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .map_err(message)?;
        let fn_root = session
            .enter(|ctx| {
                let f = ctx
                    .eval_module(
                        "let s = 0; return () => { s = (s + 3) % 1000003; return s; };",
                        "live.js",
                    )
                    .map_err(|_| "live eval failed".to_owned())?;
                ctx.root(f).ok_or_else(|| "live root failed".to_owned())
            })
            .map_err(message)??;

        let run_live = |session: &mut LiveSession, n: u64| -> Result<u64, String> {
            let before = allocs();
            session
                .enter(|ctx| {
                    let f = ctx.get_root(fn_root).expect("root alive");
                    for _ in 0..n {
                        ctx.call(f, Val::undefined(), &[]).expect("live call ok");
                    }
                })
                .map_err(message)?;
            Ok(allocs() - before)
        };
        for _ in 0..3 {
            run_live(&mut session, 1_000)?;
        }
        let small = run_live(&mut session, 1_000)?;
        let large = run_live(&mut session, 1_000_000)?;
        check_equal_allocs("live", small, large, &mut ok);
    }

    // Zero-copy HostCtx path via LiveSession::local_fn: reads & writes JS object property and
    // Uint8Array bytes in place on every JS -> Rust call with 0 Rust allocations per iteration.
    {
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .map_err(message)?;
        let run_root = session
            .enter(|ctx| {
                let bump = ctx
                    .local_fn("bump", |ctx, args| {
                        let obj = args.get(0);
                        let buf = args.get(1);
                        let idx = args.get(2).as_f64().unwrap_or(0.0) as usize;
                        let cur = ctx.get(obj, "x")?.as_f64().unwrap_or(0.0);
                        let byte = ctx.bytes(buf).map_or(0, |b| b[idx & 15]);
                        if let Some(b) = ctx.bytes_mut(buf) {
                            b[idx & 15] = byte.wrapping_add(1);
                        }
                        let next = cur + f64::from(byte);
                        ctx.set(obj, "x", Val::num(next))?;
                        Ok(Val::num(next))
                    })
                    .map_err(|_| "local_fn failed".to_owned())?;
                ctx.set_global("bump", bump)
                    .map_err(|_| "set_global failed".to_owned())?;
                let f = ctx
                    .eval_module(
                        "const state = { x: 0 }; const buf = new Uint8Array(16); return (n) => { for (let i = 0; i < n; i++) bump(state, buf, i); return state.x; };",
                        "host_ctx.js",
                    )
                    .map_err(|_| "eval host_ctx failed".to_owned())?;
                ctx.root(f).ok_or_else(|| "root failed".to_owned())
            })
            .map_err(message)??;

        let run_host_ctx = |session: &mut LiveSession, n: u64| -> Result<u64, String> {
            let before = allocs();
            session
                .enter(|ctx| {
                    let f = ctx.get_root(run_root).expect("root alive");
                    ctx.call(f, Val::undefined(), &[Val::num(n as f64)])
                        .expect("host_ctx call ok");
                })
                .map_err(message)?;
            Ok(allocs() - before)
        };
        for _ in 0..3 {
            run_host_ctx(&mut session, 1_000)?;
        }
        let small = run_host_ctx(&mut session, 1_000)?;
        let large = run_host_ctx(&mut session, 1_000_000)?;
        check_equal_allocs("host_ctx", small, large, &mut ok);
    }

    Ok(ok)
}

/// Strings, objects, closures, a Map, JSON and an error: garbage of every kind, all of it dropped with the run.
const CHURN: &str = r#"
const m = new Map();
for (let i = 0; i < 200; i++) m.set("k" + i, { i, s: String(i).repeat(3), f: () => i });
const text = JSON.stringify([...m.values()].map((v) => ({ i: v.i, s: v.s })));
let caught = 0;
try { throw new TypeError("churn") } catch (e) { caught = e.message.length }
return JSON.parse(text).length + caught;
"#;

const STATEFUL: &str = r#"
let items = [];
return {
  push(n) { items.push({ n, label: "item " + n }); return items.length },
  total() { return items.reduce((s, x) => s + x.n, 0) },
  labels() { return items.map((x) => x.label) },
};
"#;

/// Crosses `FIRST` (64k slots) inside one long-lived session per round: ephemeron WeakMap entries,
/// closures capturing transient strings, and wrapper objects all become unreachable every iteration.
const GC_CHURN: &str = r#"
const wm = new WeakMap();
return {
  round(r) {
    let sum = 0;
    for (let i = 0; i < 20000; i++) {
      const k = { i };
      const s = "tmp_" + r + "_" + i;
      const fn = () => i + s.length;
      wm.set(k, { fn, s });
      sum += fn();
    }
    return sum;
  }
};
"#;

/// One whole lifetime: a run, then a session that is called, saved, restored and called again.
fn lifetime(rt: &Runtime) -> Result<(), String> {
    rt.execute(CHURN).result.map_err(message)?;
    let (mut session, started) = rt.session(STATEFUL, &ProgramOptions::new());
    started.result.map_err(message)?;
    for n in 0..20 {
        call(&mut session, "push", &[json!(n)])?;
    }
    let bytes = to_bytes(&session.save().map_err(|e| e.to_string())?);
    drop(session);
    let state = from_bytes(&bytes).map_err(|e| e.to_string())?;
    let mut restored = rt.restore_session(&state).map_err(|e| e.to_string())?;
    call(&mut restored, "total", &[])?;
    Ok(())
}

/// One LiveSession lifetime exercising thread-local `LIVE_STORES` typed data, `local_fn`, and `Root`.
fn live_lifetime(rt: &Runtime) -> Result<(), String> {
    let mut session = rt
        .live_session("undefined;", &ProgramOptions::new())
        .map_err(message)?;
    session.set_data(vec![42u8; 256]);
    session
        .enter(|ctx| {
            let owned = Box::new([7u8; 128]);
            let f = ctx
                .local_fn("ephemeral", move |_, args| {
                    Ok(Val::num(
                        args.get(0).as_f64().unwrap_or(0.0) + owned.len() as f64,
                    ))
                })
                .expect("local_fn ok");
            let r = ctx.root(f).expect("root ok");
            let got = ctx
                .call(ctx.get_root(r).unwrap(), Val::undefined(), &[Val::num(1.0)])
                .expect("call ok");
            assert_eq!(got.as_f64(), Some(129.0));
            ctx.unroot(r);
        })
        .map_err(message)?;
    drop(session);
    Ok(())
}

fn no_leak() -> Result<bool, String> {
    let rt = Runtime::make();
    let mut ok = true;

    // 1. Whole lifetimes: execute + Session + save/to_bytes/from_bytes/restore_session Drop.
    for _ in 0..50 {
        lifetime(&rt)?;
    }
    let warm = live();
    for _ in 0..500 {
        lifetime(&rt)?;
    }
    let lifetimes_grown = (live() - warm).max(0);
    println!("gate leak.lifetimes.bytes={lifetimes_grown}");
    if lifetimes_grown != 0 {
        eprintln!("no-leak: {lifetimes_grown} bytes still live after 500 more lifetimes");
        ok = false;
    }

    // 2. Real incremental GC cycles inside a single long-lived Session crossing FIRST (> 64k allocs/round).
    let gc_grown = {
        let (mut session, started) = rt.session(GC_CHURN, &ProgramOptions::new());
        started.result.map_err(message)?;
        for r in 0..10 {
            call(&mut session, "round", &[json!(r)])?;
        }
        let warm_gc = live();
        for r in 10..30 {
            call(&mut session, "round", &[json!(r)])?;
        }
        let grown = (live() - warm_gc).max(0);
        println!("gate leak.gc.bytes={grown}");
        if grown != 0 {
            eprintln!("no-leak: {grown} bytes grew across 20 incremental GC churn rounds");
            ok = false;
        }
        grown
    };

    // 3. LiveSession create/call/drop loop verifying thread-local LIVE_STORES cleanup.
    for _ in 0..50 {
        live_lifetime(&rt)?;
    }
    let warm_live = live();
    for _ in 0..500 {
        live_lifetime(&rt)?;
    }
    let live_grown = (live() - warm_live).max(0);
    println!("gate leak.live_session.bytes={live_grown}");
    if live_grown != 0 {
        eprintln!("no-leak: {live_grown} bytes still live after 500 LiveSession lifetimes");
        ok = false;
    }

    let total_grown = lifetimes_grown + gc_grown + live_grown;
    println!("gate leak.bytes={total_grown}");
    Ok(ok)
}

/// A minimal async gate used to hold an in-flight idempotent call while `Program::suspend` runs.
#[derive(Clone, Default)]
struct Gate {
    inner: Arc<(Mutex<GateState>, Condvar)>,
}

#[derive(Default)]
struct GateState {
    entered: usize,
    waker: Option<Waker>,
}

impl Gate {
    fn wait(&self) -> GateFuture {
        let (m, c) = &*self.inner;
        m.lock().unwrap().entered += 1;
        c.notify_all();
        GateFuture { gate: self.clone() }
    }

    fn entered(&self, n: usize) {
        let (m, c) = &*self.inner;
        let mut s = m.lock().unwrap();
        while s.entered < n {
            s = c.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
        }
    }
}

struct GateFuture {
    gate: Gate,
}

impl Future for GateFuture {
    type Output = Json;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Json> {
        self.gate.inner.0.lock().unwrap().waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Real `Program::suspend` -> `to_bytes` -> `from_bytes` -> `Runtime::resume` with an in-flight
/// idempotent async host call, verifying identical outcome against an uninterrupted run.
fn durable_suspend() -> Result<(bool, usize), String> {
    let code = r#"
        const log = ["start"];
        const a = await fetchItem(20);
        const b = await fetchItem(22);
        log.push(a.label + ":" + b.label);
        return { total: a.n + b.n, log };
    "#;
    let gate = Gate::default();
    let g = gate.clone();
    let blocking_rt = Runtime::make().globals(move |_| {
        let g = g.clone();
        [(
            "fetchItem",
            HostFunction::new_async(move |_, _| {
                let f = g.wait();
                async move { Ok(HostValue::from_json(&f.await)) }
            })
            .idempotent(),
        )]
    });
    let immediate_rt = Runtime::make().globals(|_| {
        [(
            "fetchItem",
            HostFunction::new_async(move |args, _| {
                let n = args[0].as_f64().unwrap_or(0.0) as i64;
                async move {
                    Ok(HostValue::from_json(&json!({
                        "n": n,
                        "label": format!("item-{n}"),
                    })))
                }
            })
            .idempotent(),
        )]
    });

    let opts = ProgramOptions::new().run_id("durable-suspend");
    let expected = immediate_rt
        .execute_with(code, &opts)
        .result
        .map_err(message)?
        .to_json();

    let program = blocking_rt.program(code, &opts);
    let suspender = program.suspender();
    let (run_res, susp_res) = thread::scope(|s| {
        let handle = s.spawn(move || {
            gate.entered(1);
            suspender.suspend(None)
        });
        let out = program.run_resumable().map_err(|e| e.to_string());
        let susp = handle.join().unwrap().map_err(|e| e.message);
        (out, susp)
    });
    let state = match run_res? {
        RunOutcome::Suspended(s) => s.state,
        RunOutcome::Done(_) => {
            return Err("durable suspend: run finished without suspending".into());
        }
    };
    let _ = susp_res?;

    let bytes = to_bytes(&state);
    let suspend_bytes = bytes.len();
    let restored = from_bytes(&bytes).map_err(|e| e.to_string())?;
    let resumed = match immediate_rt
        .resume(&restored)
        .map_err(|e| e.to_string())?
        .run_resumable()
        .map_err(|e| e.to_string())?
    {
        RunOutcome::Done(o) => o.result.map_err(message)?.to_json(),
        RunOutcome::Suspended(_) => {
            return Err("durable suspend: resumed run suspended again".into());
        }
    };

    if resumed != expected {
        eprintln!("durable: resumed {resumed} != expected {expected}");
        return Ok((false, suspend_bytes));
    }
    Ok((true, suspend_bytes))
}

fn durable() -> Result<bool, String> {
    let rt = Runtime::make();
    let (mut steady, started) = rt.session(STATEFUL, &ProgramOptions::new());
    started.result.map_err(message)?;
    let (mut hopping, started) = rt.session(STATEFUL, &ProgramOptions::new());
    started.result.map_err(message)?;
    let mut snapshot_bytes = 0;
    let mut ok = true;
    for n in 0..200 {
        let want = call(&mut steady, "push", &[json!(n)])?;
        let got = call(&mut hopping, "push", &[json!(n)])?;
        let bytes = to_bytes(&hopping.save().map_err(|e| e.to_string())?);
        snapshot_bytes += bytes.len();
        hopping = rt
            .restore_session(&from_bytes(&bytes).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        if want != got {
            eprintln!("durable: call {n} answered {got} after restoring, {want} without");
            ok = false;
        }
    }
    for method in ["total", "labels"] {
        let (want, got) = (
            call(&mut steady, method, &[])?,
            call(&mut hopping, method, &[])?,
        );
        if want != got {
            eprintln!("durable: {method} {got} after restoring, {want} without");
            ok = false;
        }
    }
    let (susp_ok, suspend_bytes) = durable_suspend()?;
    ok &= susp_ok;
    println!("gate snapshot.bytes={snapshot_bytes}");
    println!("gate suspend.bytes={suspend_bytes}");
    Ok(ok)
}

fn main() -> ExitCode {
    let gate = std::env::args().nth(1).unwrap_or_default();
    let result = match gate.as_str() {
        "zero-alloc" => zero_alloc(),
        "no-leak" => no_leak(),
        "durable" => durable(),
        _ => Err(format!(
            "unknown gate {gate:?}: zero-alloc, no-leak or durable"
        )),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{gate}: {e}");
            ExitCode::FAILURE
        }
    }
}
