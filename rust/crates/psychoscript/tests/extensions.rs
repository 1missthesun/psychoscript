#![deny(unsafe_code)]
//! Composable host `Extension`s, the pre-booted `Runtime` image cache, grant-scope digests and suspend guards,
//! against the reference's extension surface.

#![cfg(feature = "compiler")]

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use psychoscript::{
    CompiledModule, Diagnostic, Extension, HostFunction, HostValue, Json, Outcome, Program,
    ProgramOptions, Run, RunOutcome, Runtime, Snapshot, SuspendError, SuspendGuard, Suspender,
    from_bytes, to_bytes,
};
use serde_json::json;

// ---------- helpers ----------

/// A one-shot latch a synchronous host function marks and a test thread waits on; while it is not released the
/// host global `held` is true, so a program busy-waits at a safe point for its suspender.
#[derive(Clone, Default)]
struct Gate {
    inner: Arc<(Mutex<GateState>, Condvar)>,
}

#[derive(Default)]
struct GateState {
    entered: usize,
    released: bool,
}

impl Gate {
    fn mark(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().entered += 1;
        c.notify_all();
    }

    fn wait_entered(&self, n: usize) {
        let (m, c) = &*self.inner;
        let mut s = m.lock().unwrap();
        while s.entered < n {
            s = c.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
        }
    }

    fn release(&self) {
        let (m, c) = &*self.inner;
        m.lock().unwrap().released = true;
        c.notify_all();
    }

    fn held(&self) -> bool {
        !self.inner.0.lock().unwrap().released
    }
}

/// The host globals `mark()` and `held()` a program under test uses: `mark()` tells the test it got where it wanted,
/// and `held()` keeps it spinning there until the test lets it go.
fn suspend_globals(gate: Gate) -> Vec<(String, HostValue)> {
    let marking = gate.clone();
    let holding = gate;
    vec![
        (
            "mark".to_owned(),
            HostFunction::new(move |_, _| {
                marking.mark();
                HostValue::Undefined
            })
            .into(),
        ),
        (
            "held".to_owned(),
            HostFunction::new(move |_, _| HostValue::Bool(holding.held())).into(),
        ),
    ]
}

/// Adds the gate's `mark`/`held` host globals to `rt`, made fresh for each run.
fn suspend_helpers(rt: Runtime, gate: &Gate) -> Runtime {
    let gate = gate.clone();
    rt.globals(move |_| suspend_globals(gate.clone()))
}

/// The per-run globals maker an extension may carry.
type RunGlobals = Arc<dyn Fn(&Run) -> Vec<(String, HostValue)> + Send + Sync>;

/// A composable extension for the tests: plain globals, a per-run globals maker, module aliases, boot modules and an
/// optional grant scope.
#[derive(Clone, Default)]
struct Ext {
    globals: Vec<(String, HostValue)>,
    on_run: Option<RunGlobals>,
    modules: Vec<(String, String)>,
    boot: Vec<CompiledModule>,
    scope: Option<String>,
}

impl Ext {
    fn new() -> Self {
        Self::default()
    }

    fn global(mut self, name: &str, value: impl Into<HostValue>) -> Self {
        self.globals.push((name.to_owned(), value.into()));
        self
    }

    fn on_run(
        mut self,
        f: impl Fn(&Run) -> Vec<(String, HostValue)> + Send + Sync + 'static,
    ) -> Self {
        self.on_run = Some(Arc::new(f));
        self
    }

    fn alias(mut self, specifier: &str, target: &str) -> Self {
        self.modules.push((specifier.to_owned(), target.to_owned()));
        self
    }

    fn boot(mut self, module: CompiledModule) -> Self {
        self.boot.push(module);
        self
    }

    fn scope(mut self, scope: &str) -> Self {
        self.scope = Some(scope.to_owned());
        self
    }
}

impl Extension for Ext {
    fn globals(&self, run: &Run) -> Vec<(String, HostValue)> {
        let mut out = self.globals.clone();
        if let Some(f) = &self.on_run {
            out.extend(f(run));
        }
        out
    }

    fn modules(&self) -> Vec<(String, String)> {
        self.modules.clone()
    }

    fn boot_modules(&self) -> Vec<CompiledModule> {
        self.boot.clone()
    }

    fn scope_id(&self) -> Option<String> {
        self.scope.clone()
    }
}

fn module(rt: &Runtime, name: &str, code: &str) -> CompiledModule {
    rt.compile_module(code, name)
        .unwrap_or_else(|e| panic!("{name} compiles: {}", e.message_lossy()))
}

/// Runs `program` on this thread while `during` drives its suspender on another, returning the run's outcome and what
/// `during` answered.
fn drive<T: Send>(program: Program, during: impl FnOnce(Suspender) -> T + Send) -> (RunOutcome, T) {
    let suspender = program.suspender();
    thread::scope(|s| {
        let handle = s.spawn(move || during(suspender));
        let outcome = program.run_resumable().expect("not interrupted");
        (outcome, handle.join().expect("the suspender's thread"))
    })
}

/// Suspends the run once the gate's `mark()` was called, releasing the gate afterwards.
fn suspend_run(rt: &Runtime, gate: &Gate, code: &str, run_id: &str) -> Snapshot {
    let program = rt.program(code, &ProgramOptions::new().run_id(run_id));
    let (outcome, answer) = drive(program, {
        let gate = gate.clone();
        move |s| {
            gate.wait_entered(1);
            let reply = suspend_retrying(&s);
            gate.release();
            reply
        }
    });
    let state = match outcome {
        RunOutcome::Suspended(s) => s.state,
        RunOutcome::Done(o) => panic!("expected a suspended run, got {:?}", o.result),
    };
    match answer {
        Ok(RunOutcome::Suspended(a)) => assert_eq!(a.state, state),
        other => panic!("the suspender answered {other:?}, not a suspended run"),
    }
    state
}

/// Resumes a state through `to_bytes`/`from_bytes` and runs it to its end.
fn resume_json(rt: &Runtime, state: &Snapshot) -> Json {
    let decoded = from_bytes(&to_bytes(state)).expect("the state reads back");
    let outcome = rt
        .resume(&decoded)
        .expect("the state resumes")
        .run_resumable()
        .expect("not interrupted");
    match outcome {
        RunOutcome::Done(o) => o.json().expect("a value"),
        RunOutcome::Suspended(_) => panic!("the resumed run suspended again"),
    }
}

fn json_of(outcome: &Outcome) -> Json {
    outcome
        .json()
        .unwrap_or_else(|e| panic!("a value: {}", e.message_lossy()))
}

fn diagnostic(outcome: &Outcome) -> &Diagnostic {
    match &outcome.result {
        Err(d) => d,
        Ok(v) => panic!("expected a failure, got {v}"),
    }
}

// ---------- 1. composable extensions ----------

fn a_and_b_globals() -> Vec<(&'static str, HostValue)> {
    vec![
        ("A", HostValue::object([("who", "A".into())])),
        ("B", HostValue::object([("who", "B".into())])),
    ]
}

#[test]
fn two_extensions_compose_everything_and_later_registration_wins() {
    let rt = Runtime::make();
    let a_boot = module(&rt, "a.js", "({ bootA: 'a', bootShared: 'a' })");
    let b_boot = module(&rt, "b.js", "({ bootB: 'b', bootShared: 'b' })");
    let first = Ext::new()
        .global("shared", "from-a")
        .global("onlyA", 1.0)
        .alias("collide", "A")
        .alias("only-a", "A")
        .boot(a_boot.clone())
        .scope("scope-a");
    let second = Ext::new()
        .global("shared", "from-b")
        .global("onlyB", 2.0)
        .alias("collide", "B")
        .alias("only-b", "B")
        .boot(b_boot.clone())
        .scope("scope-b");
    let rt = Runtime::make()
        .extension(first.clone())
        .extension(second.clone())
        .globals(|_| a_and_b_globals());
    let outcome = rt.execute(
        r#"import X from "collide"
        import OA from "only-a"
        import OB from "only-b"
        return [shared, onlyA, onlyB, bootA, bootB, bootShared, X.who, OA.who, OB.who]"#,
    );
    assert_eq!(
        json_of(&outcome),
        json!(["from-b", 1, 2, "a", "b", "b", "B", "A", "B"])
    );

    // Both extensions' scopes are folded into the state, so only the same composition restores it.
    let (session, _) = rt.session(
        "return { shared: () => shared, boot: () => bootShared };",
        &ProgramOptions::new(),
    );
    let saved = session.save().expect("the composed runtime saves");
    let mut restored = Runtime::make()
        .extension(first)
        .extension(second)
        .globals(|_| a_and_b_globals())
        .restore_session(&saved)
        .expect("the same composition restores");
    assert_eq!(json_of(&restored.call("shared", &[])), json!("from-b"));
    assert_eq!(json_of(&restored.call("boot", &[])), json!("b"));
    // The same boot modules and globals without the extensions' scopes are another runtime.
    let unscoped = Runtime::make()
        .boot_modules([a_boot.clone(), b_boot.clone()])
        .globals(|_| a_and_b_globals());
    assert!(unscoped.restore_session(&saved).is_err());
    let half = Runtime::make()
        .boot_modules([a_boot, b_boot])
        .scope_id("scope-a")
        .globals(|_| a_and_b_globals());
    assert!(half.restore_session(&saved).is_err());
}

#[test]
fn extensions_and_globals_compose_in_either_order() {
    let ext = || Ext::new().global("extOnly", "ext").global("collide", "ext");
    // The extension first, then a direct `globals` call: the call's entry wins a collision.
    let ext_first = Runtime::make()
        .extension(ext())
        .globals(|_| [("hostOnly", "host"), ("collide", "host")]);
    assert_eq!(
        json_of(&ext_first.execute(r#"return [extOnly, hostOnly, collide, typeof absent]"#)),
        json!(["ext", "host", "host", "undefined"])
    );
    // The direct `globals` call first, then the extension: the extension wins the same collision.
    let ext_last = Runtime::make()
        .globals(|_| [("hostOnly", "host"), ("collide", "host")])
        .extension(ext());
    assert_eq!(
        json_of(&ext_last.execute(r#"return [extOnly, hostOnly, collide, typeof absent]"#)),
        json!(["ext", "host", "ext", "undefined"])
    );
    // A later `globals` call still replaces an earlier one, as it always has.
    let replaced = Runtime::make()
        .globals(|_| [("g", "first"), ("aOnly", "a")])
        .globals(|_| [("g", "second")]);
    assert_eq!(
        json_of(&replaced.execute(r#"return [g, typeof aOnly, typeof extOnly]"#)),
        json!(["second", "undefined", "undefined"])
    );
}

#[test]
fn extension_globals_see_the_run_and_its_metadata_across_a_suspend() {
    let seen: Arc<Mutex<Vec<(String, Json)>>> = Arc::default();
    let log = seen.clone();
    let ext = Ext::new().on_run(move |run| {
        log.lock()
            .unwrap()
            .push((run.id().to_owned(), run.metadata().to_json()));
        let who = run.clone();
        let counting = run.clone();
        vec![
            (
                "who".to_owned(),
                HostFunction::new(move |_, _| HostValue::String(who.id().to_owned().into())).into(),
            ),
            (
                "bump".to_owned(),
                HostFunction::new(move |_, _| {
                    let n = counting.update_metadata(|m| {
                        let mut j = m.to_json();
                        let n = j["count"].as_f64().unwrap_or(0.0) + 1.0;
                        j["count"] = json!(n as i64);
                        *m = j.into();
                        n
                    });
                    HostValue::Number(n)
                })
                .into(),
            ),
        ]
    });
    let gate = Gate::default();
    // The host globals maker records its own calls, and the extension's maker records the run it was given.
    let rt = Runtime::make().extension(ext).globals({
        let gate = gate.clone();
        let seen = seen.clone();
        move |_| {
            seen.lock().unwrap().push(("host".to_owned(), Json::Null));
            suspend_globals(gate.clone())
        }
    });
    let code = r#"const a = who()
        const n = bump()
        mark()
        let i = 0
        while (held()) i++
        return [a, n, who()]"#;
    let state = suspend_run(&rt, &gate, code, "run-42");
    assert_eq!(resume_json(&rt, &state), json!(["run-42", 1, "run-42"]));
    let mut log = seen.lock().unwrap().clone();
    log.retain(|(name, _)| name != "host");
    // The extension's maker is called again on resume, with the run's saved metadata.
    assert_eq!(log[0], ("run-42".to_owned(), Json::Null));
    assert_eq!(log[1], ("run-42".to_owned(), json!({ "count": 1 })));
}

#[test]
fn extension_modules_alias_a_boot_modules_export() {
    let rt = Runtime::make();
    let boot = module(
        &rt,
        "std-blob.js",
        r#"class Blob {
            constructor(text) { this.text = text; }
            hello() { return "b:" + this.text; }
        }
        ({ Blob })"#,
    );
    let rt = Runtime::make().extension(Ext::new().boot(boot).alias("std:blob", "Blob"));
    let outcome = rt.execute(
        r#"import Blob from "std:blob"
        const b = new Blob("z")
        return [b.hello(), b instanceof Blob, typeof Blob]"#,
    );
    assert_eq!(json_of(&outcome), json!(["b:z", true, "function"]));
}

// ---------- 2. the pre-booted image cache ----------

/// A runtime whose boot module installs a class, a function over captured lexical state, and an object.
fn boot_rt() -> Runtime {
    let base = Runtime::make();
    let boot = module(
        &base,
        "std/kit.js",
        r#"class Counter {
            constructor(start) { this.n = start; }
            bump() { this.n += 1; return this.n; }
        }
        let seq = 0;
        function next() { return ++seq; }
        const box = { items: [] };
        ({ Counter, next, box })"#,
    );
    Runtime::make().boot_modules([boot])
}

#[test]
fn a_boot_module_runs_in_every_execution_mode() {
    let rt = boot_rt();
    let source = r#"const c = new Counter(1)
        box.items.push("x")
        return [c.bump(), next(), typeof Counter, box.items.length]"#;
    assert_eq!(json_of(&rt.execute(source)), json!([2, 1, "function", 1]));

    let compiled = rt
        .compile(
            r#"const c = new Counter(1)
            box.items.push("x")
            return [c.bump(), next(), typeof Counter, box.items.length]"#,
        )
        .expect("compiles");
    assert_eq!(
        json_of(&rt.execute(&compiled)),
        json!([2, 1, "function", 1])
    );

    let gate = Gate::default();
    let suspending = suspend_helpers(rt.clone(), &gate);
    let state = suspend_run(
        &suspending,
        &gate,
        r#"const c = new Counter(5)
        const a = next()
        mark()
        while (held()) {}
        return [a, c.bump(), next(), c instanceof Counter]"#,
        "boot-program",
    );
    assert_eq!(resume_json(&suspending, &state), json!([1, 6, 2, true]));

    let (mut session, started) = rt.session(
        r#"const c = new Counter(0)
        const kept = box
        return { bump: () => c.bump(), next, items: () => kept.items.length }"#,
        &ProgramOptions::new(),
    );
    assert!(started.result.is_ok());
    assert_eq!(json_of(&session.call("bump", &[])), json!(1));
    let saved = session.save().expect("the session saves");
    let mut restored = rt
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("reads back"))
        .expect("restores");
    assert_eq!(json_of(&restored.call("bump", &[])), json!(2));
    assert_eq!(json_of(&restored.call("next", &[])), json!(1));
    assert_eq!(json_of(&restored.call("items", &[])), json!(0));

    let mut live = rt
        .live_session("undefined;", &ProgramOptions::new())
        .expect("the live session starts");
    let made = live.eval_module(
        "return [new Counter(2).bump(), next(), box.items.length]",
        "live.js",
    );
    assert_eq!(json_of(&made), json!([3, 1, 0]));
    let again = live.eval_module("return next()", "live-again.js");
    assert_eq!(json_of(&again), json!(2));
}

#[test]
fn boot_state_is_rebuilt_for_every_run() {
    let rt = boot_rt();
    let code = r#"box.items.push(1)
        const a = next()
        return [box.items.length, a, next()]"#;
    assert_eq!(json_of(&rt.execute(code)), json!([1, 1, 2]));
    // The same runtime's second run starts from the cached image, not from the first run's state.
    assert_eq!(json_of(&rt.execute(code)), json!([1, 1, 2]));
    assert_eq!(
        json_of(&rt.execute("return [box.items.length, next()]")),
        json!([0, 1])
    );
}

#[test]
fn cloning_a_runtime_and_adding_boot_modules_leaves_the_original_alone() {
    let original = boot_rt();
    assert_eq!(
        json_of(&original.execute("return [typeof extra, box.items.length, next()]")),
        json!(["undefined", 0, 1])
    );
    let extra = module(
        &original,
        "std/extra.js",
        "const hidden = 7; ({ extra: 'yes', box: { items: ['seeded'] } })",
    );
    let extended = original.clone().boot_modules([extra]);
    assert_eq!(
        json_of(&extended.execute("return [extra, typeof hidden, box.items.length, next()]")),
        json!(["yes", "undefined", 1, 1])
    );
    // Adding to the clone invalidated only the clone's cache.
    assert_eq!(
        json_of(&original.execute("return [typeof extra, box.items.length, next()]")),
        json!(["undefined", 0, 1])
    );
}

#[test]
fn a_boot_modules_methods_reach_host_globals_lazily_with_per_run_state() {
    let base = Runtime::make();
    let boot = module(
        &base,
        "std/vfs.js",
        r#"class VirtualFile {
            constructor(path) { this.path = path; }
            read() { return __fs.read(this.path); }
        }
        ({ VirtualFile })"#,
    );
    let rt = Runtime::make()
        .globals(|run| {
            let id = run.id().to_owned();
            [(
                "__fs",
                HostValue::object([(
                    "read",
                    HostFunction::new(move |args, _| {
                        let path = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::String(format!("{id}:{path}").into())
                    })
                    .into(),
                )]),
            )]
        })
        .boot_modules([boot]);
    for (run_id, expected) in [("one", "one:/a"), ("two", "two:/a")] {
        let outcome = rt.execute_with(
            "return new VirtualFile('/a').read()",
            &ProgramOptions::new().run_id(run_id),
        );
        assert_eq!(json_of(&outcome), json!(expected));
    }
}

#[test]
fn a_later_boot_module_extends_an_earlier_ones_export() {
    let base = Runtime::make();
    let root = module(
        &base,
        "std/base.js",
        r#"class Base {
            constructor(x) { this.x = x; }
            value() { return "base:" + this.x; }
        }
        ({ Base })"#,
    );
    let derived = module(
        &base,
        "std/derived.js",
        r#"class Derived extends Base {
            value() { return "derived:" + super.value(); }
        }
        ({ Derived })"#,
    );
    let rt = Runtime::make().boot_modules([root, derived]);
    assert_eq!(
        json_of(&rt.execute(
            r#"const d = new Derived(3)
            return [d.value(), d instanceof Derived, d instanceof Base]"#
        )),
        json!(["derived:base:3", true, true])
    );
}

#[test]
fn captured_boot_lexical_state_survives_suspension_and_saving() {
    let base = Runtime::make();
    let boot = module(
        &base,
        "std/seq.js",
        "let seq = 0; function next() { return ++seq; } ({ next })",
    );
    let rt = Runtime::make().boot_modules([boot]);
    let gate = Gate::default();
    let suspending = suspend_helpers(rt.clone(), &gate);
    let state = suspend_run(
        &suspending,
        &gate,
        r#"const a = next()
        mark()
        while (held()) {}
        const b = next()
        return [a, b]"#,
        "seq",
    );
    assert_eq!(resume_json(&suspending, &state), json!([1, 2]));

    let (mut session, started) = rt.session("return { next };", &ProgramOptions::new());
    assert!(started.result.is_ok());
    assert_eq!(json_of(&session.call("next", &[])), json!(1));
    let saved = session.save().expect("the session saves");
    let mut restored = rt
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("reads back"))
        .expect("restores");
    assert_eq!(json_of(&restored.call("next", &[])), json!(2));
}

#[test]
fn instanceof_boot_classes_survives_both_kinds_of_snapshot() {
    let base = Runtime::make();
    let boot = module(
        &base,
        "std/blob.js",
        r#"class Blob {
            constructor(text) { this.text = text; }
            hello() { return "b:" + this.text; }
        }
        ({ Blob })"#,
    );
    let rt = Runtime::make().boot_modules([boot]);
    let gate = Gate::default();
    let suspending = suspend_helpers(rt.clone(), &gate);
    let state = suspend_run(
        &suspending,
        &gate,
        r#"const blob = new Blob("p")
        const before = blob instanceof Blob
        mark()
        while (held()) {}
        return [before, blob instanceof Blob, blob.hello()]"#,
        "instanceof",
    );
    assert_eq!(resume_json(&suspending, &state), json!([true, true, "b:p"]));

    let (mut session, started) = rt.session(
        r#"const blob = new Blob("s")
        return { check: () => blob instanceof Blob, hello: () => blob.hello() }"#,
        &ProgramOptions::new(),
    );
    assert!(started.result.is_ok());
    assert_eq!(json_of(&session.call("check", &[])), json!(true));
    let saved = session.save().expect("the session saves");
    let mut restored = rt
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("reads back"))
        .expect("restores");
    assert_eq!(json_of(&restored.call("check", &[])), json!(true));
    assert_eq!(json_of(&restored.call("hello", &[])), json!("b:s"));
}

#[test]
fn rich_boot_values_work_in_every_run() {
    let base = Runtime::make();
    let boot = module(
        &base,
        "std/rich.js",
        r#"const big = 123456789012345678901234567890n;
        const re = /^a(b+)$/;
        const map = new Map([["n", 2], ["big", big]]);
        const set = new Set([3, 1, 2]);
        const weak = new WeakMap();
        const bytes = new Uint8Array([9, 8, 7]);
        const url = new URL("https://example.test/a/b?q=1");
        const headers = new Headers({ "x-test": "yes" });
        function tag(strings, ...values) {
            return strings.raw[0] + values.join("|") + strings.raw[1];
        }
        const tagged = tag`left ${1 + 1} right`;
        ({ big, re, map, set, weak, bytes, url, headers, tagged })"#,
    );
    let rt = Runtime::make().boot_modules([boot]);
    let code = r#"const key = {}
        weak.set(key, "hidden")
        set.add(4)
        map.set("n", 99)
        return [
            big.toString(),
            re.exec("abbb")[1],
            map.get("n"),
            set.size,
            weak.get(key),
            bytes[2],
            url.hostname + url.pathname,
            headers.get("x-test"),
            tagged,
        ]"#;
    assert_eq!(
        json_of(&rt.execute(code)),
        json!([
            "123456789012345678901234567890",
            "bbb",
            99,
            4,
            "hidden",
            7,
            "example.test/a/b",
            "yes",
            "left 2 right"
        ])
    );
    // The next run sees the cached values, not the previous run's mutations.
    assert_eq!(
        json_of(&rt.execute(
            r#"const key = {}
            weak.set(key, "again")
            return [map.get("n"), set.size, weak.get(key), tagged]"#
        )),
        json!([2, 3, "again", "left 2 right"])
    );
}

#[test]
fn a_session_with_boot_modules_evaluates_compiled_modules_and_saves() {
    let base = Runtime::make();
    let polyfill = module(
        &base,
        "std/polyfill.js",
        r#"class Blob {
            constructor(text) { this.text = text; }
            hello() { return "b:" + this.text; }
        }
        ({ Blob })"#,
    );
    let extra = module(
        &base,
        "std/extra.js",
        "const version = 3; ({ version, label: 'extra' })",
    );
    let rt = Runtime::make().boot_modules([polyfill, extra.clone()]);
    let (mut session, started) = rt.session(
        r#"const v = version
        return { version: () => v, next: () => new Blob("s").hello() }"#,
        &ProgramOptions::new(),
    );
    assert!(started.result.is_ok());
    let fresh = rt
        .compile_module("return version * 2;", "fresh.js")
        .expect("compiles");
    assert_eq!(json_of(&session.eval_compiled(&fresh)), json!(6));
    // Re-evaluating the very same `CompiledModule` a boot module was made from.
    assert_eq!(
        json_of(&session.eval_compiled(&extra)),
        json!({ "version": 3, "label": "extra" })
    );
    assert_eq!(json_of(&session.call("next", &[])), json!("b:s"));
    let saved = session.save().expect("the session saves");
    let mut restored = rt
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("reads back"))
        .expect("restores");
    assert_eq!(json_of(&restored.call("version", &[])), json!(3));
    assert_eq!(json_of(&restored.call("next", &[])), json!("b:s"));
}

#[test]
fn a_boot_module_that_throws_fails_every_mode_cleanly() {
    let base = Runtime::make();
    let broken = module(
        &base,
        "std/broken.js",
        "throw new RangeError('boot exploded');",
    );
    let rt = Runtime::make().boot_modules([broken]);

    let check = |d: &Diagnostic| {
        let message = d.message.to_string_lossy().into_owned();
        assert!(message.contains("boot exploded"), "{message}");
        assert!(message.contains("std/broken.js"), "{message}");
    };
    check(diagnostic(&rt.execute("return 1")));
    let ran = rt
        .program("return 1", &ProgramOptions::new())
        .run()
        .expect("not interrupted");
    check(diagnostic(&ran));
    let (_, started) = rt.session("return 1", &ProgramOptions::new());
    check(diagnostic(&started));
    let live = rt
        .live_session("return 1", &ProgramOptions::new())
        .err()
        .expect("the live session fails");
    check(&live);

    let (session, _) = Runtime::make().session("return 1;", &ProgramOptions::new());
    let saved = session.save().expect("the session saves");
    let gate = Gate::default();
    let working = suspend_helpers(Runtime::make(), &gate);
    let state = suspend_run(
        &working,
        &gate,
        "mark(); while (held()) {}; return 1",
        "working",
    );
    for error in [
        rt.resume(&state).err().expect("a program's resume fails"),
        rt.restore_session(&saved).err().expect("the restore fails"),
    ] {
        assert!(error.message.contains("Boot module failed"), "{error}");
        assert!(error.message.contains("std/broken.js"), "{error}");
    }
}

#[test]
fn a_boot_module_that_leaves_microtasks_fails_cleanly() {
    let base = Runtime::make();
    let boot = module(
        &base,
        "std/jobs.js",
        "Promise.resolve().then(() => {}); ({ ready: true })",
    );
    let rt = Runtime::make().boot_modules([boot]);
    for d in [
        diagnostic(&rt.execute("return 1")),
        diagnostic(
            &rt.program("return 1", &ProgramOptions::new())
                .run()
                .expect("not interrupted"),
        ),
        diagnostic(&rt.session("return 1", &ProgramOptions::new()).1),
    ] {
        let message = d.message.to_string_lossy().into_owned();
        assert!(
            message.contains("Boot module left pending microtask jobs"),
            "{message}"
        );
    }
    let live = rt
        .live_session("return 1", &ProgramOptions::new())
        .err()
        .expect("the live session fails");
    assert!(
        live.message
            .to_string_lossy()
            .contains("Boot module left pending microtask jobs")
    );
}

#[test]
fn a_snapshot_is_tied_to_its_boot_modules() {
    let base = Runtime::make();
    let first = module(&base, "std/first.js", "({ which: 'first' })");
    let second = module(&base, "std/second.js", "({ which: 'second' })");
    let with_first = Runtime::make().boot_modules([first]);
    let without = Runtime::make();
    let with_second = Runtime::make().boot_modules([second]);

    let (session, _) = with_first.session("return { which };", &ProgramOptions::new());
    let saved = session.save().expect("the session saves");
    for other in [&without, &with_second] {
        let error = other
            .restore_session(&saved)
            .err()
            .expect("restoring under other boot modules fails");
        assert!(
            error.message.contains("other host globals"),
            "{}",
            error.message
        );
    }

    let gate = Gate::default();
    let suspending = suspend_helpers(with_first.clone(), &gate);
    let state = suspend_run(
        &suspending,
        &gate,
        "mark(); while (held()) {}; return which",
        "boot-snapshot",
    );
    for other in [without, with_second] {
        let error = suspend_helpers(other, &gate)
            .resume(&state)
            .err()
            .expect("resuming under other boot modules fails");
        assert!(
            error.message.contains("other host globals"),
            "{}",
            error.message
        );
    }
}

// ---------- 3. grant-scope digests ----------

/// A runtime with the gate's helpers and `scope_id`, when given.
fn scoped_rt(scope: Option<&str>, gate: &Gate) -> Runtime {
    let rt = suspend_helpers(Runtime::make(), gate);
    match scope {
        Some(scope) => rt.scope_id(scope),
        None => rt,
    }
}

#[test]
fn a_matching_scope_digest_restores_programs_and_sessions() {
    let gate = Gate::default();
    let rt = scoped_rt(Some("fs:/workspace/a"), &gate);
    let state = suspend_run(&rt, &gate, "mark(); while (held()) {}; return 42", "scoped");
    let same = scoped_rt(Some("fs:/workspace/a"), &gate);
    assert_eq!(resume_json(&same, &state), json!(42));

    let (session, _) = rt.session("return { value: () => 7 };", &ProgramOptions::new());
    let saved = session.save().expect("the session saves");
    let mut restored = same
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("reads back"))
        .expect("restores");
    assert_eq!(json_of(&restored.call("value", &[])), json!(7));
}

#[test]
fn a_widened_or_missing_scope_fails_to_restore() {
    let gate = Gate::default();
    let rt = scoped_rt(Some("fs:/workspace/a"), &gate);
    let state = suspend_run(&rt, &gate, "mark(); while (held()) {}; return 1", "narrow");
    for other in [scoped_rt(Some("fs:/"), &gate), scoped_rt(None, &gate)] {
        let error = other.resume(&state).err().expect("the resume fails");
        assert!(
            error.message.contains("other host globals"),
            "{}",
            error.message
        );
    }
    let (session, _) = rt.session("return { value: () => 1 };", &ProgramOptions::new());
    let saved = session.save().expect("the session saves");
    let error = scoped_rt(Some("fs:/"), &gate)
        .restore_session(&saved)
        .err()
        .expect("the restore fails");
    assert!(
        error.message.contains("other host globals"),
        "{}",
        error.message
    );
}

#[test]
fn an_extensions_scope_is_the_same_digest_as_the_runtimes() {
    let gate = Gate::default();
    let ext_rt = suspend_helpers(Runtime::make().extension(Ext::new().scope("fs:/a")), &gate);
    let plain = scoped_rt(Some("fs:/a"), &gate);
    let state = suspend_run(
        &ext_rt,
        &gate,
        "mark(); while (held()) {}; return 9",
        "ext-scope",
    );
    assert_eq!(resume_json(&plain, &state), json!(9));

    let (session, _) = ext_rt.session("return { value: () => 5 };", &ProgramOptions::new());
    let saved = session.save().expect("the session saves");
    let mut restored = plain.restore_session(&saved).expect("restores");
    assert_eq!(json_of(&restored.call("value", &[])), json!(5));
}

#[test]
fn an_extension_without_a_scope_keeps_the_plain_hosts_digest() {
    let plain = Runtime::make().globals(|_| [("value", HostValue::Number(1.0))]);
    let ext = Runtime::make().extension(Ext::new().global("value", 1.0));
    let (plain_session, plain_started) =
        plain.session("return { value: () => 1 };", &ProgramOptions::new());
    let (ext_session, ext_started) =
        ext.session("return { value: () => 1 };", &ProgramOptions::new());
    assert!(plain_started.result.is_ok() && ext_started.result.is_ok());
    let from_plain = plain_session.save().expect("the plain session saves");
    let from_ext = ext_session.save().expect("the extension session saves");
    assert_eq!(
        from_plain.0["header"]["hosts"], from_ext.0["header"]["hosts"],
        "an extension without a scope or boot modules must not change the hosts digest"
    );
    // With equal digests each runtime restores the other's state.
    plain
        .restore_session(&from_ext)
        .expect("the plain runtime restores the extension's state");
    ext.restore_session(&from_plain)
        .expect("the extension runtime restores the plain state");
}

#[test]
fn scope_digests_are_boundary_safe() {
    let joined = Runtime::make().scope_id("a;b");
    let split = Runtime::make().scope_id("a").scope_id("b");
    let (joined_session, _) = joined.session("return { value: () => 1 };", &ProgramOptions::new());
    let (split_session, _) = split.session("return { value: () => 1 };", &ProgramOptions::new());
    let one = joined_session.save().expect("joined saves");
    let two = split_session.save().expect("split saves");
    assert_ne!(one.0["header"]["hosts"], two.0["header"]["hosts"]);
    assert!(joined.restore_session(&two).is_err());
    assert!(split.restore_session(&one).is_err());

    let gate = Gate::default();
    let joined_rt = suspend_helpers(Runtime::make().scope_id("a;b"), &gate);
    let split_rt = suspend_helpers(Runtime::make().scope_id("a").scope_id("b"), &gate);
    let state = suspend_run(
        &joined_rt,
        &gate,
        "mark(); while (held()) {}; return 2",
        "joined",
    );
    let error = split_rt
        .resume(&state)
        .err()
        .expect("the cross resume fails");
    assert!(
        error.message.contains("other host globals"),
        "{}",
        error.message
    );
}

// ---------- 4. suspend guards ----------

/// Tries to suspend until it is not refused because a synchronous host call is running; any other refusal is
/// returned.
fn suspend_until_refused(s: &Suspender) -> Result<RunOutcome, SuspendError> {
    for _ in 0..4000 {
        match s.suspend(None) {
            Err(e) if !e.running.is_empty() => thread::sleep(Duration::from_millis(1)),
            other => return other,
        }
    }
    panic!("the run never left its synchronous host calls");
}

fn suspend_retrying(s: &Suspender) -> Result<RunOutcome, SuspendError> {
    let mut reply = s.suspend(None);
    for _ in 0..4000 {
        match &reply {
            Err(e) if !e.running.is_empty() => {}
            _ => break,
        }
        thread::sleep(Duration::from_millis(1));
        reply = s.suspend(None);
    }
    reply
}

/// A runtime whose `makeHandle()` hands the program a new host function carrying `guard`, plus the gate's helpers.
fn guard_rt(guard: &SuspendGuard, gate: &Gate) -> Runtime {
    let guard = guard.clone();
    let gate = gate.clone();
    Runtime::make().globals(move |_| {
        let mut globals = suspend_globals(gate.clone());
        globals.push((
            "makeHandle".to_owned(),
            HostFunction::new({
                let guard = guard.clone();
                move |_, _| {
                    let guarded =
                        HostFunction::new(|_, _| HostValue::Bool(true)).blocks_suspend(&guard);
                    HostValue::Function(guarded)
                }
            })
            .into(),
        ));
        globals
    })
}

#[test]
fn a_reachable_guard_blocks_a_suspend_until_it_is_released() {
    let guard = SuspendGuard::new("open socket 7");
    let gate = Gate::default();
    let rt = guard_rt(&guard, &gate);
    let program = rt.program(
        r#"let h = makeHandle()
        mark()
        let n = 0
        while (held() && n < 100000000) n++
        return n"#,
        &ProgramOptions::new().run_id("guarded"),
    );
    let (outcome, (refused, state)) = drive(program, {
        let guard = guard.clone();
        let gate = gate.clone();
        move |s| {
            gate.wait_entered(1);
            let refused = match suspend_until_refused(&s) {
                Err(e) => e,
                Ok(o) => panic!("suspended while the guard was active: {o:?}"),
            };
            assert!(guard.is_active());
            guard.release();
            let state = match suspend_retrying(&s) {
                Ok(RunOutcome::Suspended(s)) => s.state,
                Ok(_) => panic!("the run ended instead of suspending"),
                Err(e) => panic!("the suspend after the release was refused: {e}"),
            };
            (refused, state)
        }
    });
    assert!(
        refused.message.contains("open socket 7"),
        "{}",
        refused.message
    );
    match outcome {
        RunOutcome::Suspended(s) => assert_eq!(s.state, state),
        RunOutcome::Done(o) => panic!("expected a suspended run: {:?}", o.result),
    }
    gate.release();
    assert!(resume_json(&rt, &state).is_number());
}

#[test]
fn dropping_the_guarded_function_unblocks_a_suspend_without_releasing() {
    let guard = SuspendGuard::new("open socket 8");
    let gate = Gate::default();
    let rt = guard_rt(&guard, &gate);
    let program = rt.program(
        r#"let h = makeHandle()
        h = null
        mark()
        let n = 0
        while (held() && n < 100000000) n++
        return n"#,
        &ProgramOptions::new().run_id("dropped"),
    );
    let (outcome, (active, state)) = drive(program, {
        let guard = guard.clone();
        let gate = gate.clone();
        move |s| {
            gate.wait_entered(1);
            assert!(guard.is_active());
            let state = match suspend_retrying(&s) {
                Ok(RunOutcome::Suspended(s)) => s.state,
                Ok(_) => panic!("the run ended instead of suspending"),
                Err(e) => panic!("a dropped guarded function still blocked the suspend: {e}"),
            };
            (guard.is_active(), state)
        }
    });
    assert!(active, "the guard was never released");
    assert!(matches!(outcome, RunOutcome::Suspended(_)));
    gate.release();
    assert!(resume_json(&rt, &state).is_number());
}

#[test]
fn a_session_save_is_blocked_by_a_reachable_guard_until_released() {
    let guard = SuspendGuard::new("db transaction");
    let gate = Gate::default();
    let rt = guard_rt(&guard, &gate);
    let (mut session, started) = rt.session(
        r#"let h = makeHandle()
        return { live: () => h !== null }"#,
        &ProgramOptions::new(),
    );
    assert!(started.result.is_ok());
    assert!(guard.is_active());
    let refused = session
        .save()
        .expect_err("the active guard blocks the save");
    assert!(
        refused.message.contains("db transaction"),
        "{}",
        refused.message
    );
    assert_eq!(json_of(&session.call("live", &[])), json!(true));
    guard.release();
    session
        .save()
        .expect("the released guard lets the session save");
}

#[test]
fn a_session_save_succeeds_once_the_guarded_value_is_dropped() {
    let guard = SuspendGuard::new("db transaction 2");
    let gate = Gate::default();
    let rt = guard_rt(&guard, &gate);
    let (mut session, started) = rt.session(
        r#"let h = makeHandle()
        return { drop: () => { h = null } }"#,
        &ProgramOptions::new(),
    );
    assert!(started.result.is_ok());
    let refused = session
        .save()
        .expect_err("the active guard blocks the save");
    assert!(
        refused.message.contains("db transaction 2"),
        "{}",
        refused.message
    );
    assert!(session.call("drop", &[]).result.is_ok());
    assert!(guard.is_active());
    let saved = session
        .save()
        .expect("the dropped value lets the session save");
    let mut restored = rt
        .restore_session(&from_bytes(&to_bytes(&saved)).expect("reads back"))
        .expect("restores");
    assert!(restored.call("drop", &[]).result.is_ok());
}
