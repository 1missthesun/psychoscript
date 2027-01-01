#![cfg(feature = "modules")]
//! The ES module system end to end: static and dynamic import, exports of every shape, live read-only bindings,
//! cycles, erasable TypeScript, top-level await (including across a suspend), custom loaders, `.psbc` modules and
//! `std:*` fallthrough, the file system loader's confinement and cache, parallel graph compilation, line-number
//! preservation, and session interop.
//!
//! Everything here runs under `--no-default-features --features modules` too: the only standard library parts used
//! are `std:fs` (always present), `url` and `node:buffer`, which come from the language's own built-ins.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use psychoscript::{
    CompiledModule, Data, Diagnostic, DiagnosticKind, HostFunction, HostValue, Limits, Outcome,
    Program, ProgramOptions, RunOutcome, Runtime, Snapshot, Suspender,
};
use psychoscript_std::modules::{
    FsLoader, LoadedModule, MemoryLoader, ModuleError, ModuleLoader, Modules, PreparedEntry,
};
use psychoscript_std::{Host, Std};
use serde_json::{Value, json};

// ---- temporary directories ---------------------------------------------------------------------------------------

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// A directory that removes itself, whatever the test did.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "psychoscript-std-modules-{}-{}-{tag}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).expect("a temporary directory");
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }

    fn write(&self, relative: &str, code: &str) -> PathBuf {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("the parent directory");
        }
        std::fs::write(&path, code).expect("the file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

// ---- a module bench ----------------------------------------------------------------------------------------------

/// A module system, and the standard library a run reaches `std:fs` and friends through.
struct Bench {
    modules: Modules,
    std: Std,
}

fn module_bench(modules: Modules, cwd: &Path) -> Bench {
    let std = Std::new(Host::new(cwd)).expect("the standard library builds");
    Bench { modules, std }
}

fn base_runtime(bench: &Bench) -> Runtime {
    Runtime::make()
        .clock(bench.std.clock_provider())
        .extension(bench.std.clone())
        .extension(bench.modules.clone())
}

fn limited(bench: &Bench) -> Runtime {
    base_runtime(bench).limits(Limits {
        timeout_ms: Some(30_000),
        ..Limits::default()
    })
}

impl Bench {
    fn run(&self, code: &str) -> Outcome {
        self.modules.run_with(
            &limited(self),
            code,
            "entry.js",
            false,
            &ProgramOptions::new(),
        )
    }

    fn run_ts(&self, code: &str) -> Outcome {
        self.modules.run_with(
            &limited(self),
            code,
            "entry.ts",
            true,
            &ProgramOptions::new(),
        )
    }

    fn ok(&self, code: &str) -> Value {
        ok_json(self.run(code))
    }

    fn ok_ts(&self, code: &str) -> Value {
        ok_json(self.run_ts(code))
    }

    fn failed(&self, code: &str) -> Diagnostic {
        err_json(self.run(code))
    }

    fn failed_ts(&self, code: &str) -> Diagnostic {
        err_json(self.run_ts(code))
    }

    fn prepare(&self, code: &str, name: &str, typescript: bool) -> PreparedEntry {
        self.modules
            .prepare_entry(code, name, typescript)
            .unwrap_or_else(|error| panic!("cannot prepare {name}: {error}"))
    }
}

fn ok_json(outcome: Outcome) -> Value {
    match outcome.result {
        Ok(data) => data.to_json(),
        Err(error) => panic!("expected a value, got: {}", error.message_lossy()),
    }
}

fn err_json(outcome: Outcome) -> Diagnostic {
    match outcome.result {
        Ok(data) => panic!("expected a failure, got: {}", data.to_json()),
        Err(error) => error,
    }
}

// ---- a tracking loader -------------------------------------------------------------------------------------------

/// A memory loader that records every `load`, so a test can prove what was and was not asked for.
struct TrackingLoader {
    inner: MemoryLoader,
    calls: Mutex<Vec<(Option<String>, String)>>,
}

impl TrackingLoader {
    fn new(inner: MemoryLoader) -> Self {
        Self {
            inner,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(Option<String>, String)> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn specifiers(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|(_, specifier)| specifier)
            .collect()
    }
}

impl ModuleLoader for TrackingLoader {
    fn load(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((referrer.map(str::to_owned), specifier.to_owned()));
        self.inner.load(referrer, specifier)
    }

    fn scope_id(&self) -> Option<String> {
        self.inner.scope_id()
    }

    fn on_compiled(&self, id: &str, module: &CompiledModule, has_tla: bool) {
        self.inner.on_compiled(id, module, has_tla);
    }
}

fn tracking(loader: TrackingLoader) -> (Arc<TrackingLoader>, Modules) {
    let loader = Arc::new(loader);
    let shared: Arc<dyn ModuleLoader> = loader.clone();
    (loader, Modules::from_arc(shared))
}

/// What a scripted loader answers for one specifier.
enum Scripted {
    Source {
        id: &'static str,
        code: &'static str,
        typescript: bool,
    },
    Compiled {
        id: &'static str,
        module: CompiledModule,
        has_tla: bool,
    },
    Value {
        id: &'static str,
        value: HostValue,
    },
    Fallthrough,
    Fail(&'static str),
}

/// A loader that answers with each kind of LoadedModule itself: it proves the trait's shapes, not just the
/// shipped loaders.
struct ScriptedLoader {
    routes: Vec<(&'static str, Scripted)>,
    calls: Mutex<Vec<(Option<String>, String)>>,
}

impl ScriptedLoader {
    fn new(routes: Vec<(&'static str, Scripted)>) -> Self {
        Self {
            routes,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(Option<String>, String)> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ModuleLoader for ScriptedLoader {
    fn load(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((referrer.map(str::to_owned), specifier.to_owned()));
        let Some((_, route)) = self.routes.iter().find(|(name, _)| *name == specifier) else {
            return Ok(None);
        };
        match route {
            Scripted::Source {
                id,
                code,
                typescript,
            } => Ok(Some(LoadedModule::Source {
                id: (*id).to_owned(),
                code: (*code).to_owned(),
                typescript: *typescript,
            })),
            Scripted::Compiled {
                id,
                module,
                has_tla,
            } => Ok(Some(LoadedModule::Compiled {
                id: (*id).to_owned(),
                module: module.clone(),
                has_tla: *has_tla,
            })),
            Scripted::Value { id, value } => Ok(Some(LoadedModule::Value {
                id: (*id).to_owned(),
                value: value.clone(),
            })),
            Scripted::Fallthrough => Ok(None),
            Scripted::Fail(message) => Err((*message).to_owned()),
        }
    }
}

// ---- suspending a run from another thread ------------------------------------------------------------------------

/// A one-shot latch a host call marks, so a test thread knows the run reached the point it wants to suspend at.
#[derive(Clone, Default)]
struct Gate {
    inner: Arc<(Mutex<GateState>, Condvar)>,
}

#[derive(Default)]
struct GateState {
    entered: usize,
}

impl Gate {
    fn mark(&self) {
        let (lock, ready) = &*self.inner;
        lock.lock().unwrap_or_else(|e| e.into_inner()).entered += 1;
        ready.notify_all();
    }

    fn wait_entered(&self, count: usize) {
        let (lock, ready) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while state.entered < count {
            state = ready
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Runs `program` on this thread while `during` drives its suspender on another.
fn drive<T: Send>(program: Program, during: impl FnOnce(Suspender) -> T + Send) -> (RunOutcome, T) {
    let suspender = program.suspender();
    thread::scope(|scope| {
        let handle = scope.spawn(move || during(suspender));
        let outcome = program.run_resumable().expect("not interrupted");
        (outcome, handle.join().expect("the suspender's thread"))
    })
}

/// Runs `program` until it is suspended, with `during` deciding when: the saved state.
fn suspend_to_snapshot(program: Program, gate: &Gate) -> Snapshot {
    let (outcome, _state) = drive(program, {
        let gate = gate.clone();
        move |suspender| {
            gate.wait_entered(1);
            for _ in 0..2_000 {
                match suspender.suspend(None) {
                    Ok(RunOutcome::Suspended(suspended)) => return suspended.state,
                    Ok(RunOutcome::Done(done)) => {
                        panic!("the run ended before it suspended: {:?}", done.result)
                    }
                    // The run was momentarily inside a host call: ask again once it is back at a safe point.
                    Err(_) => thread::sleep(Duration::from_millis(2)),
                }
            }
            panic!("the run never reached a safe point");
        }
    });
    match outcome {
        RunOutcome::Suspended(suspended) => suspended.state,
        RunOutcome::Done(done) => panic!("expected a suspended run, got {:?}", done.result),
    }
}

/// Resumes a state through `to_bytes`/`from_bytes` and runs it to its end.
fn resume_json(runtime: &Runtime, state: &Snapshot) -> Value {
    let decoded =
        psychoscript::from_bytes(&psychoscript::to_bytes(state)).expect("the state reads back");
    let outcome = runtime
        .resume(&decoded)
        .unwrap_or_else(|error| panic!("the state resumes: {error}"))
        .run_resumable()
        .expect("not interrupted");
    match outcome {
        RunOutcome::Done(done) => ok_json(done),
        RunOutcome::Suspended(_) => panic!("the resumed run suspended again"),
    }
}

// ---- host globals ------------------------------------------------------------------------------------------------

/// `hostAsync(n)`: an idempotent async host call that resolves with `n`.
fn host_async(n: f64) -> HostValue {
    HostValue::from(
        HostFunction::new_async(move |_, _| async move { Ok(HostValue::Number(n)) }).idempotent(),
    )
}

fn counters() -> Arc<AtomicU32> {
    Arc::new(AtomicU32::new(0))
}

fn bump_once(counter: &Arc<AtomicU32>) -> HostValue {
    let counter = counter.clone();
    HostValue::from(HostFunction::new(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        HostValue::Undefined
    }))
}

// =================================================================================================================
// 1. Static import and export forms
// =================================================================================================================

#[test]
fn import_default_named_combined_and_namespace_forms() {
    let dir = TempDir::new("static-forms");
    let loader = MemoryLoader::new()
        .with_source("def.js", "export default \"default-value\";")
        .with_source("named.js", "export const a = 1;\nexport const b = 2;")
        .with_source(
            "combo.js",
            "export default \"D\";\nexport const a = \"A\";\nexport const b = \"B\";",
        );
    loader.insert_source("unused.js", "export const unused = 0;");
    let bench = module_bench(Modules::new(loader), dir.path());

    assert_eq!(
        bench.ok(
            r#"
            import d from "./def.js";
            import { a, b } from "./named.js";
            import comboDefault, { a as ca, b as cb } from "./combo.js";
            import * as ns from "./named.js";
            return [d, a, b, comboDefault, ca, cb, ns.a, ns.b, typeof ns.default, Object.keys(ns).sort()];
            "#
        ),
        json!(["default-value", 1, 2, "D", "A", "B", 1, 2, "undefined", ["a", "b"]])
    );
}

#[test]
fn import_side_effect_runs_the_module_exactly_once() {
    let dir = TempDir::new("side-effect");
    let side = counters();
    let loader = MemoryLoader::new()
        .with_source("side.js", "bumpSide();")
        .with_source(
            "redundant.js",
            "import \"./side.js\";\nexport const seen = 1;",
        );
    let bench = module_bench(Modules::new(loader), dir.path());
    let runtime = base_runtime(&bench)
        .globals({
            let side = side.clone();
            move |_| vec![("bumpSide".to_owned(), bump_once(&side))]
        })
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let outcome = bench.modules.run_with(
        &runtime,
        r#"
        import "./side.js";
        import "./side.js";
        import { seen } from "./redundant.js";
        return seen;
        "#,
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(1));
    assert_eq!(side.load(Ordering::SeqCst), 1, "the side effect ran once");
}

#[test]
fn export_variables_and_destructuring_bind_every_name() {
    let dir = TempDir::new("export-vars");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "vars.js",
            r#"
            export const c = 1;
            export let l = 2;
            export var v = 3;
            export const { x, y: z } = { x: 4, y: 5 };
            export const [first, ...rest] = [6, 7, 8];
            export let { p = 10, q: [q0, q1] } = { q: [11, 12] };
            "#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { c, l, v, x, z, first, rest, p, q0, q1 } from "./vars.js";
            return [c, l, v, x, z, first, rest, p, q0, q1];
            "#),
        json!([1, 2, 3, 4, 5, 6, [7, 8], 10, 11, 12])
    );
}

#[test]
fn export_functions_generators_async_functions_and_classes() {
    let dir = TempDir::new("export-fns");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "fns.js",
            r#"
            export function add(a, b) { return a + b; }
            export async function later(x) { return (await Promise.resolve(x)) + 1; }
            export function* count(n) { for (let i = 0; i < n; i++) yield i; }
            export class Point {
                constructor(x, y) { this.x = x; this.y = y; }
                sum() { return this.x + this.y; }
            }
            "#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(
            r#"
            import { add, later, count, Point } from "./fns.js";
            const point = new Point(2, 3);
            return [add(1, 2), await later(9), [...count(4)], point.sum(), point instanceof Point, Point.name];
            "#
        ),
        json!([3, 10, [0, 1, 2, 3], 5, true, "Point"])
    );
}

#[test]
fn export_default_of_every_kind() {
    let dir = TempDir::new("export-default");
    let bench = module_bench(
        Modules::new(MemoryLoader::new()
            .with_source("default_expr.js", "export default 40 + 2;")
            .with_source(
                "default_named_fn.js",
                "export default function namedFn(x) { return x * 2; }",
            )
            .with_source(
                "default_named_class.js",
                "export default class NamedThing { constructor(v) { this.v = v; } value() { return this.v; } }",
            )
            .with_source("default_anon_fn.js", "export default function (x) { return x + 1; }")
            .with_source(
                "default_anon_class.js",
                "export default class { constructor(v) { this.v = v; } }",
            )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import expr from "./default_expr.js";
            import namedFn from "./default_named_fn.js";
            import NamedThing from "./default_named_class.js";
            import anonFn from "./default_anon_fn.js";
            import AnonClass from "./default_anon_class.js";
            return [expr, namedFn(4), new NamedThing(5).value(), anonFn(1), new AnonClass(9).v,
                    namedFn.name, typeof anonFn, typeof NamedThing, typeof AnonClass];
            "#),
        json!([
            42, 8, 5, 2, 9, "namedFn", "function", "function", "function"
        ])
    );
}

#[test]
fn export_named_lists_and_string_literal_export_names() {
    let dir = TempDir::new("export-list");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "list.js",
            r#"
            const a = "A";
            const b = "B";
            const x = "X";
            export { a, b as c, x as "kebab-name" };
            "#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { a, c, "kebab-name" as kebab } from "./list.js";
            import * as ns from "./list.js";
            return [a, c, kebab, ns["kebab-name"], ns.a, Object.keys(ns).sort()];
            "#),
        json!(["A", "B", "X", "X", "A", ["a", "c", "kebab-name"]])
    );
}

#[test]
fn export_from_named_star_and_namespace_forms() {
    let dir = TempDir::new("export-from");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "other.js",
                    "export const a = 1;\nexport const b = 2;\nexport default 3;",
                )
                .with_source(
                    "reexport.js",
                    r#"
                export { a, b as c } from "./other.js";
                export * from "./other.js";
                export * as sub from "./other.js";
                export { a as "renamed-a" } from "./other.js";
                "#,
                ),
        ),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { a, b, c, sub, "renamed-a" as renamed } from "./reexport.js";
            return [a, b, c, renamed, sub.a, sub.b, sub.default, Object.keys(sub).sort()];
            "#),
        json!([1, 2, 2, 1, 1, 2, 3, ["a", "b", "default"]])
    );
}

#[test]
fn importer_references_keep_this_and_local_shadowing() {
    let dir = TempDir::new("rewrites");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "rewrite.js",
            r#"
            export let count = 7;
            export function inc() { count++; return count; }
            export function whoAmI() { return this === undefined; }
            export function tag(strings, value) { return [this === undefined, strings.raw[0], value]; }
            "#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { count, inc, whoAmI, tag } from "./rewrite.js";
            import * as ns from "./rewrite.js";
            const before = { count };
            function shadow(count) { return count; }
            const direct = whoAmI();
            const asMethod = ns.whoAmI();
            const tagged = tag`x${1}`;
            const incremented = inc();
            return [before.count, count, shadow(3), direct, asMethod, tagged, incremented];
            "#),
        json!([7, 8, 3, true, false, [true, "x", 1], 8])
    );
}

#[test]
fn reexporting_an_imported_binding_stays_live() {
    let dir = TempDir::new("reexport-live");
    let bench = module_bench(
        Modules::new(MemoryLoader::new()
            .with_source("c.js", "export let count = 1;\nexport function inc() { count++; }")
            .with_source(
                "total.js",
                "import { count, inc } from \"./c.js\";\nexport { count as total };\nexport function bump() { inc(); }",
            )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { total, bump } from "./total.js";
            const first = total;
            bump();
            return [first, total];
            "#),
        json!([1, 2])
    );
}

// =================================================================================================================
// 2. Live, read-only ESM bindings
// =================================================================================================================

#[test]
fn live_binding_updates_through_a_direct_named_import() {
    let dir = TempDir::new("live-direct");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "live.js",
            "export let count = 0;\nexport function inc() { count++; }",
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { count, inc } from "./live.js";
            const before = count;
            inc();
            inc();
            return [before, count];
            "#),
        json!([0, 2])
    );
}

#[test]
fn live_binding_updates_through_export_from() {
    let dir = TempDir::new("live-export-from");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "live.js",
                    "export let count = 0;\nexport function inc() { count++; }",
                )
                .with_source("via_export.js", "export { count, inc } from \"./live.js\";"),
        ),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { count, inc } from "./via_export.js";
            inc();
            return count;
            "#),
        json!(1)
    );
}

#[test]
fn live_binding_updates_through_export_star() {
    let dir = TempDir::new("live-export-star");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "live.js",
                    "export let count = 0;\nexport function inc() { count++; }",
                )
                .with_source("via_star.js", "export * from \"./live.js\";"),
        ),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { count, inc } from "./via_star.js";
            inc();
            inc();
            inc();
            return count;
            "#),
        json!(3)
    );
}

#[test]
fn imported_bindings_are_read_only() {
    let dir = TempDir::new("read-only");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "live.js",
            "export let count = 0;\nexport function inc() { count++; }",
        )),
        dir.path(),
    );

    // Assignment to a named import.
    assert_eq!(
        bench.ok(r#"
            import { count } from "./live.js";
            try { count = 99; return "no-throw"; } catch (e) { return [e.name, count]; }
            "#),
        json!(["TypeError", 0])
    );

    // Increment of a named import.
    assert_eq!(
        bench.ok(r#"
            import { count } from "./live.js";
            try { count++; return "no-throw"; } catch (e) { return [e.name, count]; }
            "#),
        json!(["TypeError", 0])
    );

    // Assignment through a namespace object.
    assert_eq!(
        bench.ok(r#"
            import * as ns from "./live.js";
            try { ns.count = 99; return "no-throw"; } catch (e) { return [e.name, ns.count]; }
            "#),
        json!(["TypeError", 0])
    );

    // Destructuring into a named import.
    assert_eq!(
        bench.ok(
            r#"
            import { count } from "./live.js";
            try { ({ count } = { count: 5 }); return "no-throw"; } catch (e) { return [e.name, count]; }
            "#
        ),
        json!(["TypeError", 0])
    );
}

// =================================================================================================================
// 3. Circular imports
// =================================================================================================================

#[test]
fn a_hoisted_export_function_is_callable_from_a_cycle_while_it_evaluates() {
    let dir = TempDir::new("cycle-hoisted");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "a.js",
                    r#"
                import { calledDuringB } from "./b.js";
                export function aFn(x) { return "a:" + x; }
                export let seen = null;
                export function record() { seen = calledDuringB; }
                export function during() { return calledDuringB; }
                "#,
                )
                .with_source(
                    "b.js",
                    "import { aFn } from \"./a.js\";\nexport const calledDuringB = aFn(\"b\");",
                ),
        ),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { during, aFn, seen, record } from "./a.js";
            record();
            return [during(), seen, aFn("x")];
            "#),
        json!(["a:b", "a:b", "a:x"])
    );
}

#[test]
fn live_bindings_update_cleanly_across_a_cycle() {
    let dir = TempDir::new("cycle-live");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "a.js",
                    r#"
                import { bumpFromB } from "./b.js";
                export let count = 0;
                export function inc() { count++; }
                export function callB() { bumpFromB(); }
                "#,
                )
                .with_source(
                    "b.js",
                    r#"
                import { count, inc } from "./a.js";
                export function bumpFromB() { inc(); }
                export { count } from "./a.js";
                "#,
                ),
        ),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { count, inc } from "./a.js";
            import { count as viaB, bumpFromB } from "./b.js";
            inc();
            bumpFromB();
            return [count, viaB];
            "#),
        json!([2, 2])
    );
}

#[test]
fn a_module_importing_itself_completes_without_recursion() {
    let dir = TempDir::new("cycle-self");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "self.js",
            r#"
            import * as self from "./self.js";
            export const value = 7;
            export const doubled = value * 2;
            export const viaSelf = () => self.value;
            "#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { value, doubled, viaSelf } from "./self.js";
            return [value, doubled, viaSelf()];
            "#),
        json!([7, 14, 7])
    );
}

// =================================================================================================================
// 4. Erasable TypeScript modules
// =================================================================================================================

#[test]
fn erasable_typescript_modules_erase_types_and_never_load_type_only_specifiers() {
    let dir = TempDir::new("typescript");
    let loader = TrackingLoader::new(
        MemoryLoader::new()
            .with_ts(
                "types.ts",
                r#"
                import type { T } from "./missing-types.ts";
                import { type U } from "./never-loaded.ts";

                export interface Box { value: T }
                export type Alias = U;

                export function ident<T>(x: T): T { return x; }

                export const config: { n: number } = { n: 1 };
                export const narrowed = (config as { n: number }).n;
                export const checked = { ok: true } satisfies { ok: boolean };

                export function firstLength(value: string | null): number {
                  return value!.length;
                }
                "#,
            )
            .with_ts(
                "math.ts",
                r#"
                export function add(a: number, b: number): number { return a + b; }
                export type Adder = (a: number, b: number) => number;
                "#,
            )
            .with_ts(
                "mixed.ts",
                r#"
                import { type Adder, add } from "./math.ts";
                export const sum: Adder = add;
                "#,
            ),
    );
    let (tracker, modules) = tracking(loader);
    let bench = module_bench(modules, dir.path());

    assert_eq!(
        bench.ok(r#"
            import { ident, config, narrowed, checked, firstLength } from "./types.ts";
            import { sum } from "./mixed.ts";
            return [ident(7), config.n, narrowed, checked.ok, firstLength("abcd"), sum(2, 3)];
            "#),
        json!([7, 1, 1, true, 4, 5])
    );

    // A TypeScript entry itself.
    let entry = bench
        .modules
        .prepare_entry(
            r#"
            import { add } from "./math.ts";
            const total: number = add(20, 21);
            return total;
            "#,
            "entry.ts",
            true,
        )
        .expect("a TypeScript entry prepares");
    assert!(entry.is_typescript());
    let outcome = bench.modules.run_with(
        &limited(&bench),
        entry.code(),
        "entry.ts",
        true,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(41));

    let calls = tracker.calls();
    assert!(
        !calls
            .iter()
            .any(|(_, specifier)| specifier == "./missing-types.ts"),
        "a type-only import must not be loaded: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(_, specifier)| specifier == "./never-loaded.ts"),
        "a partial type-only import must not be loaded: {calls:?}"
    );
    assert!(
        calls.iter().any(
            |(referrer, specifier)| referrer.as_deref() == Some("mixed.ts")
                && specifier == "./math.ts"
        ),
        "the value half of a mixed import must be loaded: {calls:?}"
    );
}

#[test]
fn typescript_reexports_and_ambient_declarations_are_erased() {
    let dir = TempDir::new("typescript-reexports");
    let loader = TrackingLoader::new(MemoryLoader::new().with_ts(
        "ambient.ts",
        r#"
        export type { Missing } from "./never-exported.ts";
        export interface Shape { size: number }
        export type { Shape as Form };
        export declare const ghost: number;
        export const real = 5;
        "#,
    ));
    let (tracker, modules) = tracking(loader);
    let bench = module_bench(modules, dir.path());

    assert_eq!(
        bench.ok("import { real } from \"./ambient.ts\"; return [real, typeof ghost];"),
        json!([5, "undefined"])
    );
    assert!(
        !tracker
            .specifiers()
            .iter()
            .any(|specifier| specifier == "./never-exported.ts"),
        "an erased type re-export must not be loaded: {:?}",
        tracker.calls()
    );
}

#[test]
fn a_non_erasable_enum_reports_unsupported_syntax_at_its_exact_location() {
    let dir = TempDir::new("typescript-enum");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new().with_ts("enums.ts", "// one\n// two\nexport enum Color { Red }\n"),
        ),
        dir.path(),
    );
    let diagnostic = bench.failed("import { Color } from \"./enums.ts\"; return Color.Red;");
    assert_eq!(diagnostic.kind, DiagnosticKind::UnsupportedSyntax);
    assert_eq!(diagnostic.location, Some((3, 8)));
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("TypeScript enums are not supported"),
        "message: {message}"
    );
    assert!(
        message.contains("at enums.ts:3:8"),
        "the frame names the module and location: {message}"
    );
}

// =================================================================================================================
// 5. Top-level await
// =================================================================================================================

#[test]
fn top_level_await_in_a_directly_imported_module() {
    let dir = TempDir::new("tla-direct");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "tla.js",
            "const v = await hostAsync(21);\nexport const result = v * 2;",
        )),
        dir.path(),
    );
    let runtime = base_runtime(&bench)
        .globals(|_| vec![("hostAsync".to_owned(), host_async(21.0))])
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let entry = bench
        .modules
        .prepare_entry(
            "import { result } from \"./tla.js\"; return result;",
            "entry.js",
            false,
        )
        .expect("prepares");
    assert!(entry.has_tla());
    let outcome = bench.modules.run_with(
        &runtime,
        entry.code(),
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(42));
}

#[test]
fn top_level_await_propagates_transitively_through_a_sync_middle_module() {
    let dir = TempDir::new("tla-transitive");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("leaf_tla.js", "export const value = await hostAsync(5);")
                .with_source(
                    "mid.js",
                    "import { value } from \"./leaf_tla.js\";\nexport const doubled = value * 2;",
                ),
        ),
        dir.path(),
    );
    let runtime = base_runtime(&bench)
        .globals(|_| vec![("hostAsync".to_owned(), host_async(5.0))])
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let entry = bench
        .modules
        .prepare_entry(
            "import { doubled } from \"./mid.js\"; return doubled;",
            "entry.js",
            false,
        )
        .expect("prepares");
    assert_eq!(entry.static_imports, vec!["./mid.js".to_owned()]);
    assert!(entry.has_tla(), "top-level await propagates to the entry");
    assert!(
        entry.code().contains("await __ps_mod.async"),
        "the entry awaits its async import: {}",
        entry.code()
    );
    let outcome = bench.modules.run_with(
        &runtime,
        entry.code(),
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(10));
}

#[test]
fn a_diamond_of_top_level_await_modules_evaluates_its_leaf_once() {
    let dir = TempDir::new("tla-diamond");
    let leaf_runs = counters();
    let loader = MemoryLoader::new()
        .with_source(
            "leaf_tla.js",
            "bumpLeaf();\nexport const value = await hostAsync(4);",
        )
        .with_source(
            "a.js",
            "import { value } from \"./leaf_tla.js\";\nexport const a = value + 1;",
        )
        .with_source(
            "b.js",
            "import { value } from \"./leaf_tla.js\";\nexport const b = value + 2;",
        );
    let bench = module_bench(Modules::new(loader), dir.path());
    let runtime = base_runtime(&bench)
        .globals({
            let leaf_runs = leaf_runs.clone();
            move |_| {
                vec![
                    ("hostAsync".to_owned(), host_async(4.0)),
                    ("bumpLeaf".to_owned(), bump_once(&leaf_runs)),
                ]
            }
        })
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let outcome = bench.modules.run_with(
        &runtime,
        r#"
        import { a } from "./a.js";
        import { b } from "./b.js";
        return [a, b];
        "#,
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!([5, 6]));
    assert_eq!(
        leaf_runs.load(Ordering::SeqCst),
        1,
        "the shared async leaf evaluates exactly once"
    );
}

#[test]
fn top_level_for_await_over_promises() {
    let dir = TempDir::new("tla-for-await");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "for_await.js",
            r#"
            const seen = [];
            for await (const x of [Promise.resolve(1), 2, Promise.resolve(3)]) { seen.push(x); }
            export const sum = seen[0] + seen[1] + seen[2];
            export const length = seen.length;
            "#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import { sum, length } from "./for_await.js";
            return [sum, length];
            "#),
        json!([6, 3])
    );
}

#[test]
fn a_top_level_await_cycle_completes_without_deadlock() {
    let dir = TempDir::new("tla-cycle");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "a.js",
                    r#"
                import { b, readA } from "./b.js";
                export const a = await Promise.resolve("A");
                export function readB() { return b; }
                "#,
                )
                .with_source(
                    "b.js",
                    r#"
                import { a } from "./a.js";
                export const b = await Promise.resolve("B");
                export function readA_() { return a; }
                "#,
                ),
        ),
        dir.path(),
    );
    let runtime = base_runtime(&bench).limits(Limits {
        timeout_ms: Some(10_000),
        ..Limits::default()
    });
    let outcome = bench.modules.run_with(
        &runtime,
        r#"
        import { a, readB } from "./a.js";
        import { b, readA_ } from "./b.js";
        return [a, b, readB(), readA_()];
        "#,
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(["A", "B", "B", "A"]));
}

#[test]
fn a_synchronous_prepare_refuses_a_module_with_top_level_await() {
    let dir = TempDir::new("tla-sync");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new().with_source("tla.js", "export const v = await Promise.resolve(1);"),
        ),
        dir.path(),
    );
    let error = bench
        .modules
        .prepare_module(
            "import { v } from \"./tla.js\"; return v;",
            "sync-entry.js",
            false,
        )
        .expect_err("a synchronous module cannot import top-level await");
    let message = error.to_string();
    assert!(
        message.contains("top-level await"),
        "the refusal says why: {message}"
    );
    assert!(
        message.contains("synchronous evaluation"),
        "the refusal says what it needs: {message}"
    );
}

#[test]
fn a_synchronous_precompiled_module_cannot_import_top_level_await_at_run_time() {
    let dir = TempDir::new("tla-precompiled-sync");
    let loader = MemoryLoader::new()
        .with_source("tla.js", "export const result = await Promise.resolve(3);");
    let pre = Modules::precompile(
        "import { result } from \"./tla.js\";\nexport const wrapped = result + 1;",
        "pre_sync.js",
        false,
    )
    .expect("precompiles");
    assert!(!pre.has_tla, "the module itself does not await");
    let module = CompiledModule::from_bytes(&pre.bytes).expect("its bytes decode");
    loader.insert_compiled("pre_sync.js", module, pre.has_tla);
    let bench = module_bench(Modules::new(loader), dir.path());

    let diagnostic = bench.failed("import { wrapped } from \"./pre_sync.js\"; return wrapped;");
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("Cannot synchronously import async module"),
        "message: {message}"
    );
    assert!(
        message.contains("./tla.js"),
        "message names the import: {message}"
    );
    assert!(
        message.contains("pre_sync.js"),
        "message names the importer: {message}"
    );
}

/// Prepares and suspends a run whose entry awaits a top-level-await module, that module pending in an idempotent
/// async host call until it is resumed.
fn suspend_a_top_level_await_run(
    bench: &Bench,
    gate: &Gate,
    attempts: &Arc<AtomicU32>,
) -> (Runtime, Snapshot) {
    let runtime = base_runtime(bench)
        .globals({
            let gate = gate.clone();
            let attempts = attempts.clone();
            move |_| {
                let gate = gate.clone();
                let attempts = attempts.clone();
                let host_double = HostFunction::new_async(move |args, _| {
                    gate.mark();
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let value = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                    async move {
                        if attempt == 0 {
                            // The first attempt never settles: the run has to be suspended and resumed.
                            std::future::pending::<()>().await;
                        }
                        Ok(HostValue::Number(value * 2.0))
                    }
                })
                .idempotent();
                vec![("hostDouble".to_owned(), HostValue::from(host_double))]
            }
        })
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let entry = bench
        .modules
        .prepare_entry(
            "import { result } from \"./tla_suspend.js\"; return result;",
            "entry.js",
            false,
        )
        .expect("prepares");
    let compiled = entry.compile(&runtime).expect("compiles");
    let program = runtime.program(&compiled, &ProgramOptions::new().run_id("tla-suspend"));
    let state = suspend_to_snapshot(program, gate);
    (runtime, state)
}

#[test]
fn a_top_level_await_run_suspends_mid_initialization_and_resumes_to_its_result() {
    let dir = TempDir::new("tla-suspend");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "tla_suspend.js",
            "const v = await hostDouble(21);\nexport const result = v * 2;",
        )),
        dir.path(),
    );
    let gate = Gate::default();
    let attempts = Arc::new(AtomicU32::new(0));
    let (runtime, state) = suspend_a_top_level_await_run(&bench, &gate, &attempts);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "the first host call started"
    );
    assert_eq!(resume_json(&runtime, &state), json!(84));
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "the idempotent host call ran again on resume"
    );
}

#[test]
fn resuming_against_a_different_memory_loader_scope_is_rejected() {
    let dir = TempDir::new("tla-scope-memory");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "tla_suspend.js",
            "const v = await hostDouble(21);\nexport const result = v * 2;",
        )),
        dir.path(),
    );
    let gate = Gate::default();
    let attempts = Arc::new(AtomicU32::new(0));
    let (_, state) = suspend_a_top_level_await_run(&bench, &gate, &attempts);

    let other = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "tla_suspend.js",
                    "const v = await hostDouble(21);\nexport const result = v * 2;",
                )
                .with_source("extra.js", "export const extra = 1;"),
        ),
        dir.path(),
    );
    let gate2 = Gate::default();
    let attempts2 = Arc::new(AtomicU32::new(0));
    let runtime2 = base_runtime(&other).globals({
        let gate2 = gate2.clone();
        let attempts2 = attempts2.clone();
        move |_| {
            let gate = gate2.clone();
            let attempts = attempts2.clone();
            let host_double = HostFunction::new_async(move |args, _| {
                gate.mark();
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let value = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                async move {
                    if attempt == 0 {
                        std::future::pending::<()>().await;
                    }
                    Ok(HostValue::Number(value * 2.0))
                }
            })
            .idempotent();
            vec![("hostDouble".to_owned(), HostValue::from(host_double))]
        }
    });
    let decoded = psychoscript::from_bytes(&psychoscript::to_bytes(&state)).expect("reads back");
    let error = match runtime2.resume(&decoded) {
        Ok(_) => panic!("a different loader scope must be rejected"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("other host globals"),
        "the refusal says why: {error}"
    );
}

#[test]
fn resuming_against_a_different_file_loader_root_is_rejected() {
    let dir = TempDir::new("tla-scope-fs");
    let root = dir.join("root");
    std::fs::create_dir_all(&root).expect("the root");
    dir.write(
        "root/tla_suspend.js",
        "const v = await hostDouble(21);\nexport const result = v * 2;",
    );
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    let gate = Gate::default();
    let attempts = Arc::new(AtomicU32::new(0));
    let (_, state) = suspend_a_top_level_await_run(&bench, &gate, &attempts);

    // The same files under another root: a different scope, so a different host identity.
    let other_root = dir.join("other-root");
    std::fs::create_dir_all(&other_root).expect("the other root");
    dir.write(
        "other-root/tla_suspend.js",
        "const v = await hostDouble(21);\nexport const result = v * 2;",
    );
    let other = module_bench(Modules::new(FsLoader::in_root(&other_root)), &other_root);
    let gate2 = Gate::default();
    let attempts2 = Arc::new(AtomicU32::new(0));
    let runtime2 = base_runtime(&other).globals({
        let gate2 = gate2.clone();
        let attempts2 = attempts2.clone();
        move |_| {
            let gate = gate2.clone();
            let attempts = attempts2.clone();
            let host_double = HostFunction::new_async(move |args, _| {
                gate.mark();
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let value = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                async move {
                    if attempt == 0 {
                        std::future::pending::<()>().await;
                    }
                    Ok(HostValue::Number(value * 2.0))
                }
            })
            .idempotent();
            vec![("hostDouble".to_owned(), HostValue::from(host_double))]
        }
    });
    let decoded = psychoscript::from_bytes(&psychoscript::to_bytes(&state)).expect("reads back");
    let error = match runtime2.resume(&decoded) {
        Ok(_) => panic!("a different file root must be rejected"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("other host globals"),
        "the refusal says why: {error}"
    );
}

// =================================================================================================================
// 6. Dynamic import
// =================================================================================================================

#[test]
fn dynamic_import_of_a_literal_and_a_computed_specifier() {
    let dir = TempDir::new("dynamic-computed");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "dyn.js",
            "export const name = \"dyn\";\nexport default \"dyn-default\";",
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            const one = await import("./dyn.js");
            const part = "dyn";
            const two = await import("./" + part + ".js");
            return [one.name, one.default, two.name, Object.keys(one).sort(), one === two];
            "#),
        json!(["dyn", "dyn-default", "dyn", ["default", "name"], true])
    );
}

#[test]
fn dynamic_import_coerces_its_specifier_with_to_string() {
    let dir = TempDir::new("dynamic-to-string");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("dyn.js", "export const name = \"dyn\";")),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            const fromToString = await import({ toString() { return "./dyn.js"; } });
            const fromMethod = await import({ toString: () => "./dyn.js" });
            return [fromToString.name, fromMethod.name];
            "#),
        json!(["dyn", "dyn"])
    );
}

#[test]
fn dynamic_import_of_a_sync_a_tla_and_a_transitively_tla_module() {
    let dir = TempDir::new("dynamic-tla");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("dyn.js", "export const name = \"dyn\";")
                .with_source(
                    "dyn_leaf_tla.js",
                    "export const leafValue = await Promise.resolve(10);",
                )
                .with_source(
                    "dyn_tla.js",
                    r#"
                import { leafValue } from "./dyn_leaf_tla.js";
                export const doubled = (await Promise.resolve(leafValue)) * 2;
                "#,
                ),
        ),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            const sync = await import("./dyn.js");
            const asyncModule = await import("./dyn_tla.js");
            const again = await import("./dyn_tla.js");
            return [sync.name, asyncModule.doubled, asyncModule === again];
            "#),
        json!(["dyn", 20, true])
    );
}

#[test]
fn dynamic_import_of_a_virtual_value_and_of_std_fallthroughs() {
    let dir = TempDir::new("dynamic-virtual");
    let loader = MemoryLoader::new().with_value("@rune/ui", rune_ui());
    let bench = module_bench(Modules::new(loader), dir.path());
    assert_eq!(
        bench.ok(r#"
            const ui = await import("@rune/ui");
            const fs = await import("std:fs");
            const url = await import("url");
            const buffer = await import("node:buffer");
            return [ui.version, typeof ui.createButton, typeof ui.default, typeof fs.read,
                    typeof url.URL, typeof buffer.Buffer];
            "#),
        json!([
            "1.0", "function", "object", "function", "function", "function"
        ])
    );
}

#[test]
fn dynamic_import_of_a_missing_module_rejects_catchably() {
    let dir = TempDir::new("dynamic-missing");
    let bench = module_bench(Modules::new(MemoryLoader::new()), dir.path());
    assert_eq!(
        bench.ok(r#"
            try {
              await import("./missing.js");
              return "resolved";
            } catch (e) {
              return [e.name, e.message.indexOf("Module not found") >= 0];
            }
            "#),
        json!(["Error", true])
    );
}

// =================================================================================================================
// 7. Custom loaders: virtual values, `.psbc`, and `std:*` fallthrough
// =================================================================================================================

/// A virtual host module with a function carrying its own properties.
fn rune_ui() -> HostValue {
    HostValue::object([
        ("version", HostValue::from("1.0")),
        (
            "createButton",
            HostValue::from(
                HostFunction::new(|args, _| {
                    let label = args
                        .first()
                        .and_then(HostValue::as_str)
                        .unwrap_or("")
                        .to_owned();
                    HostValue::from(format!("button:{label}"))
                })
                .properties([("kind", HostValue::from("button"))]),
            ),
        ),
    ])
}

fn opencode_host() -> HostValue {
    HostValue::object([
        ("name", HostValue::from("opencode")),
        (
            "agent",
            HostValue::from(
                HostFunction::new(|args, _| {
                    let prompt = args
                        .first()
                        .and_then(HostValue::as_str)
                        .unwrap_or("")
                        .to_owned();
                    HostValue::from(format!("agent:{prompt}"))
                })
                .properties([(
                    "start",
                    HostValue::from(HostFunction::new(|_, _| HostValue::from("started"))),
                )]),
            ),
        ),
    ])
}

#[test]
fn virtual_value_modules_work_with_default_named_and_namespace_imports() {
    let dir = TempDir::new("virtual-values");
    let loader = MemoryLoader::new()
        .with_value("@rune/ui", rune_ui())
        .with_value("opencode:host", opencode_host());
    let bench = module_bench(Modules::new(loader), dir.path());
    assert_eq!(
        bench.ok(r#"
            import ui, { createButton, version } from "@rune/ui";
            import * as rune from "@rune/ui";
            import host, { agent } from "opencode:host";
            return [
              ui.version, version, typeof createButton, createButton("go"),
              rune.createButton.kind, createButton.kind, ui === rune.default,
              host.name, agent("x"), agent.start(), agent.name
            ];
            "#),
        json!([
            "1.0",
            "1.0",
            "function",
            "button:go",
            "button",
            "button",
            true,
            "opencode",
            "agent:x",
            "started",
            "agent"
        ])
    );
}

#[test]
fn precompiled_psbc_modules_run_for_both_sync_and_tla_modules() {
    let dir = TempDir::new("psbc");
    let loader = MemoryLoader::new();

    let sync = Modules::precompile(
        "export const value = 40;\nexport default function add(a, b) { return a + b; }",
        "pre.js",
        false,
    )
    .expect("precompiles");
    assert_eq!(sync.id, "pre.js");
    assert!(!sync.bytes.is_empty());
    assert!(!sync.has_tla);
    let module = CompiledModule::from_bytes(&sync.bytes).expect("the bytes decode");
    assert_eq!(module.name(), "pre.js");
    loader.insert_compiled("pre.js", module, sync.has_tla);

    let tla = Modules::precompile(
        "export const x = await Promise.resolve(6);",
        "pre_tla.js",
        false,
    )
    .expect("precompiles");
    assert!(tla.has_tla, "the precompiled module awaits");
    let module = CompiledModule::from_bytes(&tla.bytes).expect("the bytes decode");
    loader.insert_compiled("pre_tla.js", module, tla.has_tla);

    let bench = module_bench(Modules::new(loader), dir.path());
    assert_eq!(
        bench.ok(r#"
            import add, { value } from "./pre.js";
            import { x } from "./pre_tla.js";
            return [value, add(1, 2), x];
            "#),
        json!([40, 3, 6])
    );

    let entry = bench.prepare(
        "import { x } from \"./pre_tla.js\"; return x;",
        "entry.js",
        false,
    );
    assert!(entry.has_tla());
    assert_eq!(entry.loaded_count, 1);
}

#[test]
fn a_custom_loader_falls_through_to_std_core_modules_and_url_and_buffer() {
    let dir = TempDir::new("fallthrough");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_ts(
            "helper.ts",
            "export function helper(): string { return \"local\"; }",
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"
            import fs from "std:fs";
            import { URL } from "url";
            import { Buffer } from "node:buffer";
            import { helper } from "./helper.ts";
            return [
              typeof fs.read, typeof fs.write,
              new URL("https://example.com/a/b?c=1").pathname,
              Buffer.from("hi").toString("hex"),
              helper()
            ];
            "#),
        json!(["function", "function", "/a/b", "6869", "local"])
    );
}

#[test]
fn the_loader_sees_no_referrer_for_an_entry_and_the_module_id_for_a_sub_module() {
    let dir = TempDir::new("referrer");
    let loader = TrackingLoader::new(
        MemoryLoader::new()
            .with_source(
                "a.js",
                "import { b } from \"./b.ts\";\nexport const a = b + 1;",
            )
            .with_ts("b.ts", "export const b: number = 2;"),
    );
    let (tracker, modules) = tracking(loader);
    let bench = module_bench(modules, dir.path());
    assert_eq!(
        bench.ok("import { a } from \"./a.js\"; return a;"),
        json!(3)
    );

    let calls = tracker.calls();
    assert!(
        calls
            .iter()
            .any(|(referrer, specifier)| referrer.is_none() && specifier == "./a.js"),
        "the entry import has no referrer: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(referrer, specifier)| referrer.as_deref() == Some("a.js")
                && specifier == "./b.ts"),
        "a sub-module import names its module as the referrer: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(referrer, _)| referrer.as_deref() == Some("")),
        "the entry referrer is None, never an empty string: {calls:?}"
    );
}

#[test]
fn a_scripted_custom_loader_serves_every_loaded_module_shape() {
    let dir = TempDir::new("scripted-loader");
    let pre = Modules::precompile(
        "export const preValue = 5;\nexport default \"pre\";",
        "scripted_pre.js",
        false,
    )
    .expect("precompiles");
    let compiled = CompiledModule::from_bytes(&pre.bytes).expect("decodes");
    let loader = ScriptedLoader::new(vec![
        (
            "./local.js",
            Scripted::Source {
                id: "local.js",
                code: "import { shared } from \"./shared.ts\";\nexport const local = shared + 1;",
                typescript: false,
            },
        ),
        (
            "./shared.ts",
            Scripted::Source {
                id: "shared.ts",
                code: "export const shared: number = 41;",
                typescript: true,
            },
        ),
        (
            "./compiled.js",
            Scripted::Compiled {
                id: "scripted_pre.js",
                module: compiled,
                has_tla: false,
            },
        ),
        (
            "@virtual/ns",
            Scripted::Value {
                id: "virtual:ns",
                value: HostValue::object([
                    ("answer", HostValue::from(42.0)),
                    (
                        "double",
                        HostValue::from(HostFunction::new(|args, _| {
                            let n = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                            HostValue::from(n * 2.0)
                        })),
                    ),
                ]),
            },
        ),
        ("std:fs", Scripted::Fallthrough),
        ("./broken.js", Scripted::Fail("the loader refused it")),
    ]);
    let loader = Arc::new(loader);
    let shared: Arc<dyn ModuleLoader> = loader.clone();
    let bench = module_bench(Modules::from_arc(shared), dir.path());

    assert_eq!(
        bench.ok(r#"
            import { local } from "./local.js";
            import preDefault, { preValue } from "./compiled.js";
            import { answer, double } from "@virtual/ns";
            import fs from "std:fs";
            return [local, preValue, preDefault, answer, double(21), typeof fs.read];
            "#),
        json!([42, 5, "pre", 42, 42, "function"])
    );

    let calls = loader.calls();
    for expected in [
        (None, "./local.js"),
        (Some("local.js"), "./shared.ts"),
        (None, "./compiled.js"),
        (None, "@virtual/ns"),
        (None, "std:fs"),
    ] {
        assert!(
            calls.iter().any(|(referrer, specifier)| {
                referrer.as_deref() == expected.0 && specifier == expected.1
            }),
            "missing call {expected:?} in {calls:?}"
        );
    }

    let diagnostic = bench.failed("import \"./broken.js\"; return 1;");
    assert!(
        diagnostic.message_lossy().contains("the loader refused it"),
        "the loader failure surfaces: {}",
        diagnostic.message_lossy()
    );
}

// =================================================================================================================
// 8. FsLoader security and caching
// =================================================================================================================

fn fs_fixture(dir: &TempDir) {
    dir.write("root/lib.js", "export const lib = \"lib\";");
    dir.write("root/esm.mjs", "export const esm = \"mjs\";");
    dir.write("root/typed.ts", "export const typed: string = \"ts\";");
    dir.write("root/extless", "export const extless = \"extless\";");
    dir.write("root/pkg/index.js", "export const pkg = \"pkg\";");
    dir.write(
        "root/pkgts/index.ts",
        "export const pkgts: string = \"pkgts\";",
    );
    dir.write(
        "root/sub/deep.js",
        "import { lib } from \"../lib.js\";\nexport const deep = \"deep-\" + lib;",
    );
    dir.write("outside/secret.js", "export const secret = \"secret\";");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(dir.join("outside/secret.js"), dir.join("root/link.js")).expect("a file symlink");
        symlink(dir.join("outside"), dir.join("root/linkdir")).expect("a directory symlink");
    }
}

#[test]
fn fs_loader_allows_every_import_shape_inside_its_root() {
    let dir = TempDir::new("fs-allowed");
    fs_fixture(&dir);
    let root = dir.join("root");
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);

    assert_eq!(
        bench.ok(r#"
            import { lib } from "./lib.js";
            import { esm } from "./esm.mjs";
            import { typed } from "./typed.ts";
            import { extless } from "./extless";
            import { pkg } from "./pkg";
            import { pkgts } from "./pkgts";
            import { deep } from "./sub/deep.js";
            return [lib, esm, typed, extless, pkg, pkgts, deep];
            "#),
        json!(["lib", "mjs", "ts", "extless", "pkg", "pkgts", "deep-lib"])
    );
}

#[test]
fn fs_loader_blocks_a_parent_directory_escape() {
    let dir = TempDir::new("fs-parent");
    fs_fixture(&dir);
    let root = dir.join("root");
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    let diagnostic = bench.failed("import { secret } from \"./../outside.js\"; return secret;");
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("outside the run's file system scope"),
        "message: {message}"
    );
}

#[test]
fn fs_loader_blocks_absolute_paths_and_file_urls() {
    let dir = TempDir::new("fs-absolute");
    fs_fixture(&dir);
    let root = dir.join("root");
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);

    let literal = bench.failed("import { secret } from \"/outside/secret.js\"; return secret;");
    assert!(
        literal
            .message_lossy()
            .contains("outside the run's file system scope"),
        "literal absolute path: {}",
        literal.message_lossy()
    );

    let absolute = dir.join("outside/secret.js");
    let code = format!(
        "import {{ secret }} from \"{}\"; return secret;",
        absolute.display()
    );
    let real = bench.failed(&code);
    assert!(
        real.message_lossy()
            .contains("outside the run's file system scope"),
        "a real absolute path: {}",
        real.message_lossy()
    );

    let url = bench.failed("import { secret } from \"file:///etc/passwd\"; return secret;");
    assert!(
        url.message_lossy().contains("file: URLs are not allowed"),
        "file URL: {}",
        url.message_lossy()
    );
}

#[test]
fn fs_loader_blocks_a_nul_byte_in_a_specifier() {
    let dir = TempDir::new("fs-nul");
    fs_fixture(&dir);
    let root = dir.join("root");
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    let diagnostic = bench.failed(r#"import { lib } from "./li\u0000b.js"; return lib;"#);
    assert!(
        diagnostic.message_lossy().contains("NUL byte"),
        "message: {}",
        diagnostic.message_lossy()
    );
}

#[cfg(unix)]
#[test]
fn fs_loader_blocks_symlinks_that_lead_outside_the_root() {
    let dir = TempDir::new("fs-symlink");
    fs_fixture(&dir);
    let root = dir.join("root");
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);

    let file = bench.failed("import { secret } from \"./link.js\"; return secret;");
    assert!(
        file.message_lossy()
            .contains("outside the run's file system scope"),
        "a file symlink: {}",
        file.message_lossy()
    );

    let directory = bench.failed("import { secret } from \"./linkdir/secret.js\"; return secret;");
    assert!(
        directory
            .message_lossy()
            .contains("outside the run's file system scope"),
        "a directory symlink: {}",
        directory.message_lossy()
    );
}

#[test]
fn fs_loader_cache_hits_and_invalidates_on_a_changed_file() {
    let dir = TempDir::new("fs-cache");
    let root = dir.join("root");
    dir.write("root/direct.js", "export const direct = \"direct-1\";");
    dir.write(
        "root/mid.js",
        "import { leaf } from \"./leaf.js\";\nexport const combo = () => \"mid:\" + leaf;",
    );
    dir.write("root/leaf.js", "export const leaf = \"leaf-1\";");

    let loader = FsLoader::in_root(&root);
    let bench = module_bench(Modules::new(loader.clone()), &root);
    let entry = r#"
        import { direct } from "./direct.js";
        import { combo } from "./mid.js";
        return [direct, combo()];
    "#;

    // Run 1: everything is read and compiled.
    assert_eq!(bench.ok(entry), json!(["direct-1", "mid:leaf-1"]));
    let misses_after_first = loader.cache_misses();
    let hits_after_first = loader.cache_hits();
    assert!(misses_after_first > 0, "the first run compiles the files");
    assert_eq!(hits_after_first, 0, "nothing was cached yet");

    // Run 2: no edit, so every import is a hit and nothing is read again.
    assert_eq!(bench.ok(entry), json!(["direct-1", "mid:leaf-1"]));
    assert!(
        loader.cache_hits() > hits_after_first,
        "an unchanged run hits the cache: {} -> {}",
        hits_after_first,
        loader.cache_hits()
    );
    assert_eq!(
        loader.cache_misses(),
        misses_after_first,
        "an unchanged run reads nothing again"
    );

    // Run 3: a direct dependency and a two-hop transitive leaf both changed, with new lengths.
    dir.write("root/direct.js", "export const direct = \"direct-2222\";");
    dir.write("root/leaf.js", "export const leaf = \"leaf-3333\";");
    assert_eq!(bench.ok(entry), json!(["direct-2222", "mid:leaf-3333"]));
    assert!(
        loader.cache_misses() > misses_after_first,
        "an edited file is read again: {} -> {}",
        misses_after_first,
        loader.cache_misses()
    );
}

// ---- several roots and a resolver of the embedder's own ------------------------------------------------------------

#[test]
fn fs_loader_multi_root_entry_imports_follow_root_order() {
    let dir = TempDir::new("fs-roots-order");
    dir.write("root1/shared.js", "export const where = \"root1\";");
    dir.write("root1/only-first.js", "export const where = \"root1\";");
    dir.write("root2/shared.js", "export const where = \"root2\";");
    dir.write("root2/only-second.js", "export const where = \"root2\";");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    let entry = r#"
        import { where as shared } from "./shared.js";
        import { where as second } from "./only-second.js";
        return [shared, second];
    "#;

    let first = FsLoader::in_roots([root1.clone(), root2.clone()]);
    assert_eq!(
        first.base_dir(),
        root1.as_path(),
        "the first root is the base"
    );
    assert_eq!(first.roots(), &[root1.clone(), root2.clone()]);
    let bench = module_bench(Modules::new(first.clone()), &root1);
    assert_eq!(bench.ok(entry), json!(["root1", "root2"]));

    // Reversing the roots reverses which file shadows which, and changes the loader's identity.
    let reversed = FsLoader::in_roots([root2.clone(), root1.clone()]);
    assert_eq!(reversed.base_dir(), root2.as_path());
    assert_eq!(reversed.roots(), &[root2.clone(), root1.clone()]);
    let bench = module_bench(Modules::new(reversed.clone()), &root2);
    assert_eq!(bench.ok(entry), json!(["root2", "root2"]));
    assert_ne!(
        first.scope_id(),
        reversed.scope_id(),
        "root order is part of the loader's identity"
    );
}

#[test]
fn fs_loader_bare_specifiers_resolve_across_roots_when_enabled() {
    let dir = TempDir::new("fs-roots-bare");
    dir.write("root1/pkg/util.js", "export const where = \"root1\";");
    dir.write("root2/pkg/util.js", "export const where = \"root2\";");
    dir.write("root2/pkg/extra.js", "export const where = \"root2\";");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    let entry = r#"
        import { where as shadowed } from "pkg/util.js";
        import { where as extensionless } from "pkg/util";
        import { where as fallback } from "pkg/extra";
        return [shadowed, extensionless, fallback];
    "#;

    let loader = FsLoader::in_roots([root1.clone(), root2.clone()]).with_bare_in_roots(true);
    let bench = module_bench(Modules::new(loader), &root1);
    assert_eq!(
        bench.ok(entry),
        json!(["root1", "root1", "root2"]),
        "an earlier root shadows a later one, and a missing file falls through to the next root"
    );

    let reversed = FsLoader::in_roots([root2.clone(), root1.clone()]).with_bare_in_roots(true);
    let bench = module_bench(Modules::new(reversed), &root2);
    assert_eq!(bench.ok(entry), json!(["root2", "root2", "root2"]));
}

#[test]
fn fs_loader_bare_specifiers_are_left_to_the_host_by_default() {
    let dir = TempDir::new("fs-roots-bare-off");
    dir.write("root1/pkg/util.js", "export const where = \"root1\";");
    let root1 = dir.join("root1");
    let loader = FsLoader::in_roots([root1.clone()]);

    // The file exists, but a bare specifier is the host's to answer: nothing is read and nothing is cached.
    assert!(matches!(loader.load(None, "pkg/util.js"), Ok(None)));
    assert!(matches!(loader.load(None, "pkg/util"), Ok(None)));
    assert_eq!(
        loader.cache_misses(),
        0,
        "no file was read for a bare specifier"
    );

    let bench = module_bench(Modules::new(loader), &root1);
    let diagnostic = bench.failed("import \"pkg/util.js\"; return 1;");
    assert!(
        !diagnostic.message_lossy().contains("Module not found"),
        "the loader did not answer it as a missing file: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn fs_loader_bare_in_roots_still_falls_through_to_host_modules() {
    let dir = TempDir::new("fs-roots-fallthrough");
    dir.write("root1/local.js", "export const local = \"local\";");
    // A directory a bare specifier could be mistaken for: a built-in namespace still belongs to the host.
    #[cfg(unix)]
    {
        dir.write("root1/std:/fs.js", "export const read = null;");
        dir.write("root1/node:/buffer.js", "export const Buffer = null;");
    }
    let root1 = dir.join("root1");
    let loader = FsLoader::in_roots([root1.clone()]).with_bare_in_roots(true);
    assert!(matches!(loader.load(None, "std:fs"), Ok(None)));
    assert!(matches!(loader.load(None, "node:buffer"), Ok(None)));
    assert!(matches!(loader.load(None, "url"), Ok(None)));

    let bench = module_bench(Modules::new(loader), &root1);
    assert_eq!(
        bench.ok(r#"
            import fs from "std:fs";
            import { URL } from "url";
            import { Buffer } from "node:buffer";
            import { local } from "./local.js";
            return [
              typeof fs.read,
              new URL("https://example.com/a/b?c=1").pathname,
              Buffer.from("hi").toString("hex"),
              local
            ];
            "#),
        json!(["function", "/a/b", "6869", "local"])
    );

    assert_eq!(
        bench.ok(r#"
            try {
              await import("not-a-root-package");
              return "resolved";
            } catch (e) {
              return String(e.message).includes("not-a-root-package");
            }
            "#),
        json!(true),
        "a bare specifier no root has is the host's to refuse, not the loader's to find"
    );
}

#[cfg(unix)]
#[test]
fn fs_loader_multi_root_blocks_escapes_through_every_route() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("fs-roots-escape");
    dir.write("root1/local.js", "export const local = 1;");
    dir.write("outside/secret.js", "export const secret = \"secret\";");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    std::fs::create_dir_all(&root2).expect("the second root");
    symlink(dir.join("outside/secret.js"), root1.join("link.js")).expect("a file symlink");

    let loader = FsLoader::in_roots([root1.clone(), root2.clone()]).with_bare_in_roots(true);
    let bench = module_bench(Modules::new(loader), &root1);

    let relative =
        bench.failed("import { secret } from \"./../outside/secret.js\"; return secret;");
    assert!(
        relative
            .message_lossy()
            .contains("outside the run's file system scope"),
        "a relative escape: {}",
        relative.message_lossy()
    );

    let bare =
        bench.failed("import { secret } from \"pkg/../../outside/secret.js\"; return secret;");
    assert!(
        bare.message_lossy()
            .contains("outside the run's file system scope"),
        "a bare escape is refused, never swallowed as not found: {}",
        bare.message_lossy()
    );

    let linked = bench.failed("import { secret } from \"link.js\"; return secret;");
    assert!(
        linked
            .message_lossy()
            .contains("outside the run's file system scope"),
        "a link out of the roots: {}",
        linked.message_lossy()
    );
}

#[cfg(unix)]
#[test]
fn fs_loader_resolver_is_confined_to_the_roots() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("fs-roots-resolver-escape");
    dir.write("root1/local.js", "export const local = 1;");
    dir.write("outside/secret.js", "export const secret = \"secret\";");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    std::fs::create_dir_all(&root2).expect("the second root");
    symlink(dir.join("outside/secret.js"), root1.join("link.js")).expect("a file symlink");

    let outside = dir.join("outside/secret.js");
    let linked = root1.join("link.js");
    let loader = FsLoader::in_roots([root1.clone(), root2.clone()]).with_resolver(
        move |_referrer, specifier, _roots| match specifier {
            "@evil/absolute" => Ok(Some(outside.clone())),
            "@evil/link" => Ok(Some(linked.clone())),
            _ => Ok(None),
        },
    );
    let bench = module_bench(Modules::new(loader), &root1);

    let absolute = bench.failed("import { secret } from \"@evil/absolute\"; return secret;");
    assert!(
        absolute
            .message_lossy()
            .contains("outside the run's file system scope"),
        "a resolver's absolute path outside the roots is denied: {}",
        absolute.message_lossy()
    );

    let link = bench.failed("import { secret } from \"@evil/link\"; return secret;");
    assert!(
        link.message_lossy()
            .contains("outside the run's file system scope"),
        "a resolver's link out of the roots is denied: {}",
        link.message_lossy()
    );
}

#[test]
fn fs_loader_resolver_loads_caches_and_invalidates_transitively() {
    let dir = TempDir::new("fs-roots-resolver");
    dir.write(
        "root2/special/math.js",
        "import { leaf } from \"./leaf.js\";\nexport const value = () => \"math-1:\" + leaf;",
    );
    dir.write("root2/special/leaf.js", "export const leaf = \"leaf-1\";");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    std::fs::create_dir_all(&root1).expect("the first root");

    let loader = FsLoader::in_roots([root1.clone(), root2.clone()]).with_resolver(
        |_referrer, specifier, roots| match specifier {
            "@lib/math" => Ok(Some(roots[1].join("special/math.js"))),
            _ => Ok(None),
        },
    );
    let bench = module_bench(Modules::new(loader.clone()), &root1);
    let entry = r#"import { value } from "@lib/math"; return value();"#;

    assert_eq!(bench.ok(entry), json!("math-1:leaf-1"));
    let misses = loader.cache_misses();
    let hits = loader.cache_hits();
    assert!(misses > 0, "the first run reads the file");

    assert_eq!(bench.ok(entry), json!("math-1:leaf-1"));
    assert!(
        loader.cache_hits() > hits,
        "an unchanged run is served from the cache: {} -> {}",
        hits,
        loader.cache_hits()
    );
    assert_eq!(loader.cache_misses(), misses, "nothing was read again");

    dir.write(
        "root2/special/leaf.js",
        "export const leaf = \"leaf-22222\";",
    );
    assert_eq!(bench.ok(entry), json!("math-1:leaf-22222"));
    assert!(
        loader.cache_misses() > misses,
        "a changed leaf invalidates the module that imports it: {} -> {}",
        misses,
        loader.cache_misses()
    );
}

#[test]
fn fs_loader_resolver_falls_through_and_surfaces_refusals() {
    let dir = TempDir::new("fs-roots-resolver-fallthrough");
    dir.write("root1/local.js", "export const local = \"local\";");
    let root1 = dir.join("root1");
    let loader =
        FsLoader::in_roots([root1.clone()]).with_resolver(|_referrer, specifier, _roots| {
            if specifier == "@boom" {
                Err("the host refused it".to_owned())
            } else {
                Ok(None)
            }
        });
    let bench = module_bench(Modules::new(loader), &root1);
    assert_eq!(
        bench.ok("import { local } from \"./local.js\"; return local;"),
        json!("local"),
        "a resolver that answers None leaves the default rules in charge"
    );

    let error = bench
        .modules
        .prepare_entry("import \"@boom\"; return 1;", "entry.js", false)
        .expect_err("the resolver refused the specifier");
    assert!(
        matches!(error, ModuleError::Load { .. }),
        "a resolver's refusal is a load error: {error}"
    );
    assert!(
        error.to_string().contains("the host refused it"),
        "the refusal says why: {error}"
    );
}

#[test]
fn fs_loader_multi_root_cache_invalidates_across_roots() {
    let dir = TempDir::new("fs-roots-cross-cache");
    dir.write(
        "root1/main.js",
        "import { leaf } from \"extra/leaf.js\";\nexport const combo = () => \"main:\" + leaf;",
    );
    dir.write("root2/extra/leaf.js", "export const leaf = \"leaf-1\";");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    let loader = FsLoader::in_roots([root1.clone(), root2.clone()]).with_bare_in_roots(true);
    let bench = module_bench(Modules::new(loader.clone()), &root1);
    let entry = "import { combo } from \"./main.js\"; return combo();";

    assert_eq!(bench.ok(entry), json!("main:leaf-1"));
    let misses = loader.cache_misses();
    let hits = loader.cache_hits();
    assert_eq!(bench.ok(entry), json!("main:leaf-1"));
    assert!(loader.cache_hits() > hits, "the second run hits the cache");
    assert_eq!(
        loader.cache_misses(),
        misses,
        "the second run reads nothing"
    );

    dir.write("root2/extra/leaf.js", "export const leaf = \"leaf-99999\";");
    assert_eq!(bench.ok(entry), json!("main:leaf-99999"));
    assert!(
        loader.cache_misses() > misses,
        "a leaf under the second root invalidates an importer under the first"
    );
}

#[test]
fn fs_loader_same_filename_in_two_roots_never_collides() {
    let dir = TempDir::new("fs-roots-collide");
    dir.write("root1/helper.js", "export const who = \"root1\";");
    dir.write("root2/helper.js", "export const who = \"root2\";");
    dir.write(
        "root1/a.js",
        "import { who } from \"./helper.js\";\nexport const a = \"a:\" + who;",
    );
    dir.write(
        "root2/b.js",
        "import { who } from \"./helper.js\";\nexport const b = \"b:\" + who;",
    );
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    let loader = FsLoader::in_roots([root1.clone(), root2.clone()]);
    let bench = module_bench(Modules::new(loader), &root1);

    assert_eq!(
        bench.ok(r#"
            import { a } from "./a.js";
            import { b } from "./b.js";
            return [a, b];
            "#),
        json!(["a:root1", "b:root2"]),
        "each caller's helper is its own module, not the other root's"
    );
}

#[test]
fn fs_loader_with_no_roots_answers_nothing() {
    let dir = TempDir::new("fs-roots-empty");
    let loader = FsLoader::in_roots(Vec::<PathBuf>::new());
    assert!(loader.roots().is_empty());
    assert_eq!(loader.base_dir(), Path::new("."));
    assert!(matches!(loader.load(None, "std:fs"), Ok(None)));
    assert!(
        loader.load(None, "./x.js").is_err(),
        "with no root there is nowhere to look"
    );

    let bench = module_bench(Modules::new(loader), dir.path());
    let diagnostic = bench.failed("import \"./x.js\"; return 1;");
    assert!(
        diagnostic.message_lossy().contains("Module not found"),
        "message: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn fs_loader_scope_id_tells_every_configuration_apart() {
    let dir = TempDir::new("fs-roots-scope");
    let root1 = dir.join("root1");
    let root2 = dir.join("root2");
    std::fs::create_dir_all(&root1).expect("the first root");
    std::fs::create_dir_all(&root2).expect("the second root");

    let shapes = [
        FsLoader::in_roots([root1.clone(), root2.clone()]),
        FsLoader::in_roots([root2.clone(), root1.clone()]),
        FsLoader::in_roots([root1.clone(), root2.clone()]).with_bare_in_roots(true),
        FsLoader::in_roots([root1.clone(), root2.clone()]).with_resolver(|_, _, _| Ok(None)),
    ];
    let ids: Vec<String> = shapes
        .iter()
        .map(|loader| loader.scope_id().expect("a file loader has an identity"))
        .collect();
    for (index, left) in ids.iter().enumerate() {
        for right in &ids[index + 1..] {
            assert_ne!(left, right, "each loader shape has its own identity");
        }
    }

    // One root named either way is the same loader, so it keeps the same identity.
    assert_eq!(
        FsLoader::in_root(root1.clone()).scope_id(),
        FsLoader::in_roots([root1.clone()]).scope_id()
    );
}

// =================================================================================================================
// 9. Parallel graph compilation
// =================================================================================================================

/// Which extension module `i` uses: a mix of JavaScript and TypeScript.
fn module_extension(i: usize) -> &'static str {
    if i.is_multiple_of(2) { "js" } else { "ts" }
}

const GRAPH_MODULES: usize = 24;

/// One module of a 24-module diamond/chain: it imports the next module (so the chain reaches a deep leaf) and,
/// for the first half, the one after that (so the graph has diamonds to deduplicate).
fn graph_module(i: usize, tla: bool) -> String {
    let mut code = String::new();
    if i + 1 < GRAPH_MODULES {
        code.push_str(&format!(
            "import {{ step as n1, boom as b1 }} from \"./m{:02}.{}\";\n",
            i + 1,
            module_extension(i + 1)
        ));
        if i < 12 {
            code.push_str(&format!(
                "import {{ step as n2 }} from \"./m{:02}.{}\";\n",
                i + 2,
                module_extension(i + 2)
            ));
        }
    }
    code.push_str(&format!("export const value = {i};\n"));
    if i + 1 == GRAPH_MODULES {
        if tla {
            code.push_str("export const ready = await Promise.resolve(1);\n");
        }
        code.push_str("export function step() { return value; }\n");
        code.push_str("export function boom() {\n  throw new Error(\"deep boom\");\n}\n");
    } else {
        let second = if i < 12 { " + n2()" } else { "" };
        code.push_str(&format!(
            "export function step() {{ return value + n1(){second}; }}\n"
        ));
        code.push_str("export function boom() {\n  return b1();\n}\n");
    }
    code
}

fn expected_graph_total() -> u64 {
    fn step(i: usize, memo: &mut [Option<u64>; GRAPH_MODULES]) -> u64 {
        if let Some(value) = memo[i] {
            return value;
        }
        let mut value = i as u64;
        if i + 1 < GRAPH_MODULES {
            value += step(i + 1, memo);
        }
        if i < 12 {
            value += step(i + 2, memo);
        }
        memo[i] = Some(value);
        value
    }
    let mut memo = [None; GRAPH_MODULES];
    step(0, &mut memo)
}

fn assert_deep_graph(bench: &Bench, tla: bool) {
    let total = bench.prepare(
        "import { step } from \"./m00.js\"; return step();",
        "entry.js",
        false,
    );
    assert_eq!(total.has_tla(), tla, "graph top-level await propagation");
    let outcome = bench.modules.run_with(
        &limited(bench),
        total.code(),
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(expected_graph_total()));
    // Deterministic across a second run, which is served from the loader's compiled cache.
    let again = bench.modules.run_with(
        &limited(bench),
        total.code(),
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(again), json!(expected_graph_total()));

    let diagnostic = bench.failed("import { boom } from \"./m00.js\"; return boom();");
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("at boom (m23.ts:4:9)"),
        "the deep leaf frame is exact: {message}"
    );
    assert!(
        message.contains("at boom (m22.js:5:10)"),
        "the caller frame is exact: {message}"
    );
    // A stack shows the innermost ten frames (the reference's V8-shaped limit), and every one of them is a module
    // frame of the chain at its exact line and column.
    assert_eq!(
        message.matches("at boom (").count(),
        10,
        "the ten innermost frames are module frames: {message}"
    );
    assert!(
        message.contains("at boom (m14.js:5:10)"),
        "the tenth frame is the tenth module of the chain: {message}"
    );
}

#[test]
fn a_twenty_four_module_graph_compiles_in_parallel_on_memory() {
    let dir = TempDir::new("graph-memory");
    let loader = MemoryLoader::new();
    for i in 0..GRAPH_MODULES {
        let code = graph_module(i, false);
        let id = format!("m{i:02}.{}", module_extension(i));
        if i.is_multiple_of(2) {
            loader.insert_source(id, code);
        } else {
            loader.insert_ts(id, code);
        }
    }
    let bench = module_bench(Modules::new(loader), dir.path());
    assert_deep_graph(&bench, false);
}

#[test]
fn a_twenty_four_module_graph_compiles_in_parallel_on_disk() {
    let dir = TempDir::new("graph-fs");
    let root = dir.join("root");
    for i in 0..GRAPH_MODULES {
        dir.write(
            &format!("root/m{i:02}.{}", module_extension(i)),
            &graph_module(i, false),
        );
    }
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    assert_deep_graph(&bench, false);
}

#[test]
fn a_twenty_four_module_graph_with_top_level_await_still_aggregates_exactly() {
    let dir = TempDir::new("graph-tla");
    let loader = MemoryLoader::new();
    for i in 0..GRAPH_MODULES {
        let code = graph_module(i, true);
        let id = format!("m{i:02}.{}", module_extension(i));
        if i.is_multiple_of(2) {
            loader.insert_source(id, code);
        } else {
            loader.insert_ts(id, code);
        }
    }
    let bench = module_bench(Modules::new(loader), dir.path());
    let entry = bench.prepare(
        "import { step } from \"./m00.js\"; return step();",
        "entry.js",
        false,
    );
    assert!(entry.has_tla());
    let outcome = bench.modules.run_with(
        &limited(&bench),
        entry.code(),
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    assert_eq!(ok_json(outcome), json!(expected_graph_total()));
}

// =================================================================================================================
// 10. Line-number preservation
// =================================================================================================================

#[test]
fn multi_line_imports_keep_the_lines_of_what_follows() {
    let dir = TempDir::new("lines-import");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "dep.js",
            r#"export const a = 1;
export const b = 2;
export function fail() {
  throw new Error("dep boom");
}
"#,
        )),
        dir.path(),
    );
    assert_eq!(
        bench.ok(r#"import {
  a,
  b,
} from "./dep.js";
return [a, b];
"#),
        json!([1, 2])
    );

    let diagnostic = bench.failed(
        r#"import {
  a,
  b,
  fail,
} from "./dep.js";
return [a, b, fail()];
"#,
    );
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("at fail (dep.js:4:9)"),
        "the multi-line import did not move the frame: {message}"
    );
    assert_eq!(diagnostic.location, Some((4, 9)));
}

#[test]
fn multi_line_type_imports_keep_the_lines_of_what_follows() {
    let dir = TempDir::new("lines-type-import");
    let loader = TrackingLoader::new(MemoryLoader::new().with_ts(
        "uses_types.ts",
        r#"import type {
  Foo,
  Bar,
} from "./types.ts";
export function pair(foo: Foo, bar: Bar): [Foo, Bar] {
  return [foo, bar];
}
"#,
    ));
    let (tracker, modules) = tracking(loader);
    let bench = module_bench(modules, dir.path());
    assert_eq!(
        bench.ok(r#"
            import { pair } from "./uses_types.ts";
            return pair({ n: 1 }, { s: "b" });
            "#),
        json!([{ "n": 1 }, { "s": "b" }])
    );
    assert!(
        !tracker
            .calls()
            .iter()
            .any(
                |(referrer, specifier)| referrer.as_deref() == Some("uses_types.ts")
                    && specifier == "./types.ts"
            ),
        "a multi-line type-only import is erased: {:?}",
        tracker.calls()
    );
}

#[test]
fn a_thrown_error_names_the_exact_javascript_module_frame() {
    let dir = TempDir::new("lines-js");
    let bench = module_bench(
        Modules::new(MemoryLoader::new()
            .with_source(
                "boom.js",
                "export function boom() {\n  throw new Error(\"boom\");\n}\n",
            )
            .with_source(
                "caller.js",
                "import { boom } from \"./boom.js\";\nexport function call() {\n  return boom();\n}\n",
            )),
        dir.path(),
    );
    let stack = bench.ok(r#"
        import { call } from "./caller.js";
        try { call(); } catch (e) { return [e.stack, e.message]; }
        "#);
    let stack = stack.as_array().expect("two strings");
    let stack = stack[0].as_str().expect("the stack");
    assert!(stack.contains("at boom (boom.js:2:9)"), "stack: {stack}");
    assert!(stack.contains("at call (caller.js:3:10)"), "stack: {stack}");

    let diagnostic = bench.failed("import { call } from \"./caller.js\"; return call();");
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("at boom (boom.js:2:9)"),
        "message: {message}"
    );
    assert_eq!(diagnostic.location, Some((2, 9)));
}

#[test]
fn a_thrown_error_names_the_exact_typescript_module_frame() {
    let dir = TempDir::new("lines-ts");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_ts(
            "boom.ts",
            "export function boom(cause: string): never {\n  throw new Error(cause);\n}\n",
        )),
        dir.path(),
    );
    let stack = bench.ok_ts(
        r#"
        import { boom } from "./boom.ts";
        try { boom("ts boom"); } catch (e) { return e.stack; }
        "#,
    );
    let stack = stack.as_str().expect("a stack").to_owned();
    assert!(stack.contains("at boom (boom.ts:2:9)"), "stack: {stack}");

    let diagnostic =
        bench.failed_ts("import { boom } from \"./boom.ts\"; return boom(\"ts boom\");");
    assert_eq!(diagnostic.location, Some((2, 9)));
    assert!(
        diagnostic.message_lossy().contains("at boom (boom.ts:2:9)"),
        "message: {}",
        diagnostic.message_lossy()
    );
}

// =================================================================================================================
// 11. Session and LiveSession interop
// =================================================================================================================

#[test]
fn a_session_calls_a_prepared_entry_and_restores_from_its_saved_state() {
    let dir = TempDir::new("session");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "counter.js",
            "export let total = 0;\nexport function bump(n) { total += n; return total; }",
        )),
        dir.path(),
    );
    let entry = bench.prepare(
        r#"
        import { bump } from "./counter.js";
        function step(n) { return bump(n); }
        return { step };
        "#,
        "entry.js",
        false,
    );
    assert_eq!(entry.static_imports, vec!["./counter.js".to_owned()]);
    let runtime = limited(&bench);
    let compiled = entry.compile(&runtime).expect("compiles");
    let (mut session, start) = runtime.session(&compiled, &ProgramOptions::new());
    assert!(start.result.is_ok(), "the session's top level runs");

    let call = |session: &mut psychoscript::Session, n: i32| {
        let outcome = session.call("step", &[Data::from_json(&json!(n))]);
        ok_json(outcome)
    };
    assert_eq!(call(&mut session, 1), json!(1));
    assert_eq!(call(&mut session, 2), json!(3));
    assert_eq!(call(&mut session, 3), json!(6));

    let saved = session.save().expect("the session saves");
    let decoded = psychoscript::from_bytes(&psychoscript::to_bytes(&saved)).expect("reads back");
    let mut restored = runtime
        .restore_session(&decoded)
        .expect("the session restores");
    assert_eq!(call(&mut restored, 4), json!(10));
    assert_eq!(call(&mut restored, 10), json!(20));
}

#[test]
fn prepared_modules_run_in_a_session_and_in_a_live_session() {
    let dir = TempDir::new("eval-compiled");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_ts(
            "helper.ts",
            "export function helper(n: number): number { return n * 10; }",
        )),
        dir.path(),
    );
    let module = bench
        .modules
        .prepare_module(
            "import { helper } from \"./helper.ts\";\nreturn helper(2) + 1;",
            "eval_entry.js",
            false,
        )
        .expect("a synchronous module prepares");

    let runtime = limited(&bench);
    let (mut session, start) = runtime.session("return 0", &ProgramOptions::new());
    assert!(start.result.is_ok());
    assert_eq!(ok_json(session.eval_compiled(&module)), json!(21));

    let mut live = runtime
        .live_session("return 0", &ProgramOptions::new())
        .expect("a live session starts");
    assert_eq!(ok_json(live.eval_compiled(&module)), json!(21));
}

// ---- adversarial review regressions -----------------------------------------------------------------------------

#[test]
fn concurrent_tla_cycle_through_promise_cache_does_not_deadlock() {
    let loader = MemoryLoader::new()
        .with_source("x.js", "export const x = await slowCall();")
        .with_source(
            "l.js",
            r#"
import "./x.js";
import * as c from "./c.js";
export const done = true;
export const hasC = typeof c === "object";
"#,
        )
        .with_source(
            "c.js",
            r#"
import * as l from "./l.js";
export const fromL = typeof l === "object";
"#,
        );
    let modules = Modules::new(loader);
    let rt = Runtime::make()
        .extension(modules.clone())
        .globals(|_| {
            vec![(
                "slowCall",
                HostValue::from(HostFunction::new_async(|_, _| async {
                    thread::sleep(Duration::from_millis(10));
                    Ok(HostValue::from(42.0))
                })),
            )]
        })
        .limits(Limits {
            timeout_ms: Some(5_000),
            ..Limits::default()
        });
    let out = modules
        .run(
            &rt,
            r#"
const [l, c] = await Promise.all([import("./l.js"), import("./c.js")]);
return { done: l.done, hasC: l.hasC, fromL: c.fromL };
"#,
            "entry.js",
            false,
        )
        .json()
        .expect("concurrent TLA cycle must settle without deadlock");
    assert_eq!(out, json!({ "done": true, "hasC": true, "fromL": true }));
}

#[test]
fn failed_sync_module_caches_its_error_and_evaluates_once() {
    let calls = Arc::new(AtomicU32::new(0));
    let calls_ref = calls.clone();
    let loader = MemoryLoader::new().with_source(
        "boom.js",
        r#"
bump();
throw new Error("boom-once");
"#,
    );
    let modules = Modules::new(loader);
    let rt = Runtime::make()
        .extension(modules.clone())
        .globals(move |_| {
            let c = calls_ref.clone();
            vec![(
                "bump",
                HostValue::from(HostFunction::new(move |_, _| {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(HostValue::Undefined)
                })),
            )]
        });
    let out = modules
        .run(
            &rt,
            r#"
const errs = [];
for (let i = 0; i < 2; i++) {
  try {
    await import("./boom.js");
  } catch (e) {
    errs.push(e.message);
  }
}
return errs;
"#,
            "entry.js",
            false,
        )
        .json()
        .expect("failed sync module should reject both times");
    assert_eq!(out, json!(["boom-once", "boom-once"]));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn dynamic_import_during_tla_sync_prefix_waits_for_evaluation() {
    let loader = MemoryLoader::new().with_source(
        "self_tla.js",
        r#"
const selfPromise = import("./self_tla.js").then(() => "resolved");
const winner = await Promise.race([
  selfPromise,
  delay().then(() => "pending"),
]);
export const seen = winner;
"#,
    );
    let modules = Modules::new(loader);
    let rt = Runtime::make()
        .extension(modules.clone())
        .globals(|_| {
            vec![(
                "delay",
                HostValue::from(HostFunction::new_async(|_, _| async {
                    thread::sleep(Duration::from_millis(15));
                    Ok(HostValue::Undefined)
                })),
            )]
        })
        .limits(Limits {
            timeout_ms: Some(5_000),
            ..Limits::default()
        });
    let out = modules
        .run(
            &rt,
            r#"
import { seen } from "./self_tla.js";
return seen;
"#,
            "entry.js",
            false,
        )
        .json()
        .expect("self dynamic import should stay pending until evaluation finishes");
    assert_eq!(out, json!("pending"));
}

#[test]
fn module_namespace_is_sealed_and_tagged_as_module() {
    let loader = MemoryLoader::new().with_source(
        "m.js",
        r#"
export let count = 1;
export function inc() { count++; }
"#,
    );
    let modules = Modules::new(loader);
    let rt = Runtime::make().extension(modules.clone());
    let out = modules
        .run(
            &rt,
            r#"
import * as ns from "./m.js";
const sealed = Object.isSealed(ns);
const tag = Object.prototype.toString.call(ns);
let delThrew = false;
try { delete ns.count; } catch (e) { delThrew = e instanceof TypeError; }
let addThrew = false;
try { ns.extra = 1; } catch (e) { addThrew = e instanceof TypeError; }
let redefThrew = false;
try { Object.defineProperty(ns, "count", { value: 999 }); } catch (e) { redefThrew = e instanceof TypeError; }
ns.inc();
return { sealed, tag, delThrew, addThrew, redefThrew, count: ns.count };
"#,
            "entry.js",
            false,
        )
        .json()
        .expect("namespace immutability check");
    assert_eq!(
        out,
        json!({
            "sealed": true,
            "tag": "[object Module]",
            "delThrew": true,
            "addThrew": true,
            "redefThrew": true,
            "count": 2,
        })
    );
}

#[test]
fn ambiguous_export_star_excludes_colliding_names_and_keeps_explicit_overrides() {
    let loader = MemoryLoader::new()
        .with_source(
            "a.js",
            "export const shared = 'a'; export const onlyA = 1; export const overridden = 'a';",
        )
        .with_source(
            "b.js",
            "export const shared = 'b'; export const onlyB = 2; export const overridden = 'b';",
        )
        .with_source(
            "barrel.js",
            r#"
export * from "./a.js";
export * from "./b.js";
export const overridden = "explicit";
"#,
        );
    let modules = Modules::new(loader);
    let rt = Runtime::make().extension(modules.clone());
    let out = modules
        .run(
            &rt,
            r#"
import * as b from "./barrel.js";
return {
  hasShared: "shared" in b,
  onlyA: b.onlyA,
  onlyB: b.onlyB,
  overridden: b.overridden,
  keys: Object.keys(b).sort(),
};
"#,
            "entry.js",
            false,
        )
        .json()
        .expect("export * ambiguity resolution");
    assert_eq!(
        out,
        json!({
            "hasShared": false,
            "onlyA": 1,
            "onlyB": 2,
            "overridden": "explicit",
            "keys": ["onlyA", "onlyB", "overridden"],
        })
    );
}

#[test]
fn parenthesized_and_ts_wrapped_imported_calls_keep_undefined_this() {
    let loader = MemoryLoader::new().with_ts(
        "callee.ts",
        r#"
export function whoAmI(this: unknown): boolean {
  return this === undefined;
}
export function tag(this: unknown, parts: TemplateStringsArray): boolean {
  return this === undefined && parts[0] === "ok";
}
"#,
    );
    let modules = Modules::new(loader);
    let rt = Runtime::make().extension(modules.clone());
    let out = modules
        .run(
            &rt,
            r#"
import { whoAmI, tag } from "./callee.ts";
type Fn = () => boolean;
return {
  plain: whoAmI(),
  parens: (whoAmI)(),
  tsAs: (whoAmI as Fn)(),
  tsNonNull: (whoAmI!)(),
  taggedParens: (tag)`ok`,
};
"#,
            "entry.ts",
            true,
        )
        .json()
        .expect("wrapped calls");
    assert_eq!(
        out,
        json!({
            "plain": true,
            "parens": true,
            "tsAs": true,
            "tsNonNull": true,
            "taggedParens": true,
        })
    );
}

#[test]
fn exporting_undeclared_local_fails_at_prepare_time() {
    let loader = MemoryLoader::new().with_source("bad.js", "export { globalThis };");
    let modules = Modules::new(loader);
    let err = modules
        .prepare_entry(
            "import { globalThis } from './bad.js'; return 1;",
            "entry.js",
            false,
        )
        .expect_err("exporting undeclared binding must fail");
    let diag = err.into_diagnostic();
    assert_eq!(diag.kind, DiagnosticKind::ParseError);
    assert!(
        diag.message_lossy().contains("is not defined"),
        "unexpected diagnostic: {}",
        diag.message_lossy()
    );
}

#[test]
fn dynamic_import_rejects_symbol_and_throwing_to_string_asynchronously() {
    let loader = MemoryLoader::new();
    let modules = Modules::new(loader);
    let rt = Runtime::make().extension(modules.clone());
    let out = modules
        .run(
            &rt,
            r#"
let syncThrew = false;
let symRejected = false;
let objRejected = false;
let p1, p2;
try {
  p1 = import(Symbol.iterator);
  p2 = import({ toString() { throw new Error("bad-str"); } });
} catch {
  syncThrew = true;
}
try { await p1; } catch (e) { symRejected = e instanceof TypeError; }
try { await p2; } catch (e) { objRejected = e.message === "bad-str"; }
return { syncThrew, symRejected, objRejected };
"#,
            "entry.js",
            false,
        )
        .json()
        .expect("dynamic import rejection checks");
    assert_eq!(
        out,
        json!({
            "syncThrew": false,
            "symRejected": true,
            "objRejected": true,
        })
    );
}

#[test]
fn hashbang_module_and_entry_lower_cleanly_preserving_line_numbers() {
    let loader = MemoryLoader::new().with_source(
        "cli.js",
        "#!/usr/bin/env node\nexport function boom() {\n  throw new Error('hb');\n}\n",
    );
    let modules = Modules::new(loader);
    let rt = Runtime::make().extension(modules.clone());
    let stack = modules
        .run(
            &rt,
            "#!/usr/bin/env node\nimport { boom } from './cli.js';\ntry { boom(); } catch (e) { return e.stack; }\n",
            "entry.js",
            false,
        )
        .json()
        .expect("hashbang run")
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        stack.contains("at boom (cli.js:3:9)"),
        "expected exact cli.js:3:9 frame, got: {stack}"
    );
}

#[test]
fn return_await_entry_reports_has_tla() {
    let modules = Modules::new(MemoryLoader::new());
    let entry = modules
        .prepare_entry("return await Promise.resolve(7);", "entry.js", false)
        .expect("prepare_entry");
    assert!(entry.has_tla());
}

#[test]
fn fs_loader_invalidates_mid_module_when_leaf_becomes_tla() {
    let dir = TempDir::new("fs-tla-inval");
    dir.write("leaf.js", "export const v = 10;");
    dir.write(
        "mid.js",
        "import { v } from './leaf.js';\nexport const doubled = v * 2;\n",
    );
    let loader = FsLoader::in_root(dir.path());
    let modules = Modules::new(loader.clone());
    let rt = Runtime::make().extension(modules.clone());

    let r1 = modules
        .run(
            &rt,
            "import { doubled } from './mid.js'; return doubled;",
            "entry.js",
            false,
        )
        .json()
        .expect("sync run");
    assert_eq!(r1, json!(20));

    // Edit leaf.js so it now uses top-level await (different length + mtime).
    dir.write("leaf.js", "export const v = await Promise.resolve(21);\n");

    let r2 = modules
        .run(
            &rt,
            "import { doubled } from './mid.js'; return doubled;",
            "entry.js",
            false,
        )
        .json()
        .expect("tla run after leaf edit");
    assert_eq!(r2, json!(42));
}

// ---- compile limits & stack budget ---------------------------------------------------------------------------------

/// A module whose source is exactly `limit` bytes: it exports `v` and pads the rest with a comment.
fn padded_module(limit: usize) -> String {
    let head = "export const v = 1; //";
    assert!(limit >= head.len(), "the padding needs {head:?} to fit");
    format!("{head}{}", "x".repeat(limit - head.len()))
}

fn small_limits(max_source_bytes: usize) -> Limits {
    Limits {
        max_source_bytes: Some(max_source_bytes),
        ..Limits::default()
    }
}

/// Runs an importing entry on a thread with a small stack of its own, which a module nested too deeply to compile
/// in place would exhaust.
fn run_on_a_small_stack(modules: Modules, runtime: Runtime) -> Value {
    thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            ok_json(modules.run(
                &runtime,
                "import { v } from \"./deep.js\"; return v;",
                "entry.js",
                false,
            ))
        })
        .expect("the small-stack thread")
        .join()
        .expect("a nested module must not exhaust the driving thread's stack")
}

#[test]
fn a_module_over_a_small_max_source_bytes_is_refused_like_a_large_entry() {
    let dir = TempDir::new("limits-module");
    let limit = 512;
    let loader = MemoryLoader::new()
        .with_source("big.js", padded_module(limit + 1))
        .with_source("small.js", "export const v = 1;");
    let bench = module_bench(
        Modules::new(loader).with_limits(small_limits(limit)),
        dir.path(),
    );

    let module_error = bench.failed("import { v } from \"./big.js\"; return v;");
    assert_eq!(module_error.kind, DiagnosticKind::ParseError);
    assert_eq!(
        module_error.message_lossy(),
        format!("Program is larger than {limit} bytes.")
    );
    assert_eq!(
        module_error.location, None,
        "a source too large to parse has no location in it"
    );

    // The same limit refuses an entry with the same message: a module is not treated more gently.
    let entry_error = bench.failed(&format!("return 1;{}", " ".repeat(limit)));
    assert_eq!(entry_error.kind, DiagnosticKind::ParseError);
    assert_eq!(entry_error.message_lossy(), module_error.message_lossy());
    assert_eq!(entry_error.location, None);

    // A module that fits is still prepared, and runs.
    assert_eq!(
        bench.ok("import { v } from \"./small.js\"; return v;"),
        json!(1)
    );
}

#[test]
fn a_module_exactly_at_max_source_bytes_compiles_despite_lowering_overhead() {
    let dir = TempDir::new("limits-boundary");
    let limit = 512;
    let code = padded_module(limit);
    assert_eq!(code.len(), limit, "the module sits on the boundary");
    let loader = MemoryLoader::new().with_source("exact.js", code);
    let bench = module_bench(
        Modules::new(loader).with_limits(small_limits(limit)),
        dir.path(),
    );
    assert_eq!(
        bench.ok("import { v } from \"./exact.js\"; return v;"),
        json!(1),
        "lowering wraps the module, and the wrapper must not push it over its own limit"
    );
}

#[test]
fn precompile_enforces_default_source_limit_at_the_raw_source_boundary() {
    let limit = psychoscript::DEFAULT_MAX_SOURCE_BYTES;

    // A module right at DEFAULT_MAX_SOURCE_BYTES must precompile despite the lowering wrapper.
    let exact = padded_module(limit);
    assert_eq!(exact.len(), limit);
    Modules::precompile(&exact, "exact.js", false)
        .expect("a module at DEFAULT_MAX_SOURCE_BYTES must precompile despite lowering overhead");

    // An oversized source with invalid syntax must be refused for its size before oxc parses it.
    let prefix = "const =; //";
    let oversized = format!("{prefix}{}", "x".repeat(limit + 1 - prefix.len()));
    assert_eq!(oversized.len(), limit + 1);
    let err = Modules::precompile(&oversized, "oversized.js", false)
        .expect_err("an oversized source must be refused");
    match err {
        ModuleError::Parse { diagnostic, .. } => {
            assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
            assert_eq!(
                diagnostic.message_lossy(),
                format!("Program is larger than {limit} bytes.")
            );
            assert_eq!(diagnostic.location, None);
        }
        other => panic!("expected ModuleError::Parse before parsing, got {other:?}"),
    }
}

#[test]
fn lowering_expansion_overhead_is_capped_in_precompile_and_prepare_entry() {
    // ~6 KB raw source whose aliased import rewriting expands to ~4 MiB when lowered.
    let long_name = "a".repeat(4096);
    let expanding = format!(
        "import {{ {long_name} as x }} from \"./dep.js\";\n{}",
        "x;".repeat(1000)
    );
    assert!(
        expanding.len() < 16_384,
        "raw source ({} bytes) must fit well under 16 KiB",
        expanding.len()
    );

    // 1) Modules::precompile refuses pathological lowering expansion under default limits.
    let err = Modules::precompile(&expanding, "expand.js", false)
        .expect_err("quadratic aliased-import lowering expansion must be refused in precompile");
    match err {
        ModuleError::Parse { diagnostic, .. } => {
            assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
            assert!(
                diagnostic
                    .message_lossy()
                    .contains("Lowered program is larger than"),
                "{}",
                diagnostic.message_lossy()
            );
            assert_eq!(diagnostic.location, None);
        }
        other => panic!("expected ModuleError::Parse for lowering cap, got {other:?}"),
    }

    // 2) Modules::prepare_entry refuses expansion under max_source_bytes: Some(16_384) for both
    // an imported module and the entry itself.
    let loader = MemoryLoader::new()
        .with_source("dep.js", format!("export const {long_name} = 1;"))
        .with_source("expand.js", expanding.clone());
    let modules = Modules::new(loader).with_limits(small_limits(16_384));

    let err = modules
        .prepare_entry("import './expand.js'; return 1;", "entry.js", false)
        .expect_err("expanding imported module must be refused under 16 KiB limit");
    match err {
        ModuleError::Parse { name, diagnostic } => {
            assert_eq!(name, "expand.js");
            assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
            assert!(
                diagnostic
                    .message_lossy()
                    .contains("Lowered program is larger than"),
                "{}",
                diagnostic.message_lossy()
            );
        }
        other => panic!("expected ModuleError::Parse for imported module, got {other:?}"),
    }

    let err = modules
        .prepare_entry(&expanding, "entry.js", false)
        .expect_err("expanding entry must be refused under 16 KiB limit");
    match err {
        ModuleError::Parse { name, diagnostic } => {
            assert_eq!(name, "entry.js");
            assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
            assert!(
                diagnostic
                    .message_lossy()
                    .contains("Lowered program is larger than"),
                "{}",
                diagnostic.message_lossy()
            );
        }
        other => panic!("expected ModuleError::Parse for entry, got {other:?}"),
    }
}

#[test]
fn the_embedders_runtime_bounds_modules_without_limits_on_the_module_system() {
    let dir = TempDir::new("limits-runtime");
    let limit = 512;
    let loader = MemoryLoader::new().with_source("big.js", padded_module(limit + 1));
    let modules = Modules::new(loader);
    let std = Std::new(Host::new(dir.path())).expect("the standard library builds");
    let rt = Runtime::make()
        .extension(std)
        .extension(modules.clone())
        .limits(small_limits(limit));

    let diagnostic = err_json(modules.run(
        &rt,
        "import { v } from \"./big.js\"; return v;",
        "entry.js",
        false,
    ));
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(
        diagnostic.message_lossy(),
        format!("Program is larger than {limit} bytes.")
    );
    assert_eq!(diagnostic.location, None);

    let compile_error = modules
        .compile_entry(
            &rt,
            "import { v } from \"./big.js\"; return v;",
            "entry.js",
            false,
        )
        .expect_err("compiling the entry must refuse the module");
    assert_eq!(compile_error.kind, DiagnosticKind::ParseError);
    assert_eq!(
        compile_error.message_lossy(),
        format!("Program is larger than {limit} bytes.")
    );

    let prepare_error = modules
        .prepare_entry_with(
            &rt,
            "import { v } from \"./big.js\"; return v;",
            "entry.js",
            false,
        )
        .expect_err("preparing the entry must refuse the module");
    let prepare_diagnostic = prepare_error
        .diagnostic()
        .expect("a parse refusal keeps its diagnostic");
    assert_eq!(prepare_diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(
        prepare_diagnostic.message_lossy(),
        format!("Program is larger than {limit} bytes.")
    );
    assert_eq!(prepare_diagnostic.location, None);
}

#[test]
fn a_raised_max_source_bytes_admits_a_module_over_the_default() {
    let dir = TempDir::new("limits-raised");
    // Comfortably over the 256 KiB default, and still only a comment to parse.
    let big = format!("export const v = 7; //{}", "x".repeat(300 * 1024));
    let raised = 512 * 1024;
    let entry = "import { v } from \"./big.js\"; return v;";

    // Through the embedder's runtime alone.
    let modules = Modules::new(MemoryLoader::new().with_source("big.js", big.clone()));
    let rt = Runtime::make()
        .extension(modules.clone())
        .limits(small_limits(raised));
    assert_eq!(
        ok_json(modules.run(&rt, entry, "entry.js", false)),
        json!(7)
    );

    // And through the module system's own limits, on a runtime with the default.
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("big.js", big))
            .with_limits(small_limits(raised)),
        dir.path(),
    );
    assert_eq!(bench.ok(entry), json!(7));
}

#[test]
fn a_dynamic_import_enforces_the_module_systems_limits() {
    let dir = TempDir::new("limits-dynamic");
    let limit = 512;
    let loader = MemoryLoader::new().with_source("big.js", padded_module(limit + 1));
    let bench = module_bench(
        Modules::new(loader).with_limits(small_limits(limit)),
        dir.path(),
    );
    let diagnostic = bench.failed("const m = await import(\"./big.js\"); return m.v;");
    assert!(
        diagnostic
            .message_lossy()
            .contains(&format!("Program is larger than {limit} bytes.")),
        "the dynamic root is refused for its size: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn compile_stack_bytes_is_honoured_for_deeply_nested_modules() {
    let code = format!("export const v = {}1{};", "(".repeat(200), ")".repeat(200));
    let budget = 64 << 10;

    // The module system's own compile stack budget.
    let modules = Modules::new(MemoryLoader::new().with_source("deep.js", code.clone()))
        .with_compile_stack_bytes(budget);
    let rt = Runtime::make().extension(modules.clone());
    assert_eq!(run_on_a_small_stack(modules, rt), json!(1));

    // And the embedder's runtime alone.
    let modules = Modules::new(MemoryLoader::new().with_source("deep.js", code));
    let rt = Runtime::make()
        .extension(modules.clone())
        .compile_stack_bytes(budget);
    assert_eq!(run_on_a_small_stack(modules, rt), json!(1));
}

#[test]
fn with_limits_refuses_invalid_limits_as_the_runtime_does() {
    let modules = Modules::new(MemoryLoader::new());
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        modules.with_limits(Limits {
            max_source_bytes: Some(0),
            ..Limits::default()
        })
    }));
    let payload = match caught {
        Ok(_) => panic!("max_source_bytes = 0 must be refused"),
        Err(payload) => payload,
    };
    assert_eq!(
        payload.downcast_ref::<String>().map(String::as_str),
        Some("max_source_bytes must be at least 1."),
        "the refusal is the runtime's own"
    );
}

#[test]
fn deeply_nested_modules_do_not_overflow_stack_during_lowering() {
    // 1) Over MAX_COMPILE_LEVELS (65,536) but well under the 256 KiB source limit: refused unparsed.
    let extreme = format!("export const v = {};", "(".repeat(70_000));
    let err = Modules::precompile(&extreme, "extreme.js", false)
        .expect_err("70,000 nested parens must be refused before oxc parses");
    let diag = err.diagnostic().expect("parse diagnostic");
    assert_eq!(diag.kind, DiagnosticKind::ParseError);
    assert!(
        diag.message_lossy().contains("nested too deeply"),
        "{}",
        diag.message_lossy()
    );

    let modules = Modules::new(MemoryLoader::new().with_source("extreme.js", extreme));
    let err = modules
        .prepare_entry(
            r#"import { v } from "./extreme.js"; return v;"#,
            "entry.js",
            false,
        )
        .expect_err("deeply nested imported module must be refused");
    assert_eq!(
        err.diagnostic().expect("parse diagnostic").kind,
        DiagnosticKind::ParseError
    );

    // 2) Over MAX_NESTING (2,000) AST levels: refused cleanly after parsing on a sized stack, before semantic/lowering.
    let over_ast = format!(
        "export const v = {}1{};",
        "(".repeat(2_100),
        ")".repeat(2_100)
    );
    let err = Modules::precompile(&over_ast, "over_ast.js", false)
        .expect_err("2,100 nested parens must be refused");
    let diag = err.diagnostic().expect("parse diagnostic");
    assert_eq!(diag.kind, DiagnosticKind::ParseError);
    assert!(
        diag.message_lossy()
            .contains("nested more than 2000 levels deep"),
        "{}",
        diag.message_lossy()
    );

    // 3) Deep but valid modules on a 512 KiB driving thread (both parens and a tight unary-op chain):
    // lowering must move to a sized helper thread instead of overflowing the caller's stack.
    let budget = 64 << 10;
    let deep_parens = format!("export const v = {}1{};", "(".repeat(600), ")".repeat(600));
    let modules = Modules::new(MemoryLoader::new().with_source("deep.js", deep_parens))
        .with_compile_stack_bytes(budget);
    let rt = Runtime::make().extension(modules.clone());
    assert_eq!(run_on_a_small_stack(modules, rt), json!(1));

    let deep_unary = format!("export const v = {}true;", "!".repeat(1_800));
    let modules = Modules::new(MemoryLoader::new().with_source("deep.js", deep_unary))
        .with_compile_stack_bytes(budget);
    let rt = Runtime::make().extension(modules.clone());
    assert_eq!(run_on_a_small_stack(modules, rt), json!(true));
}

#[test]
fn deeply_nested_typescript_qualified_names_and_namespaces_are_rejected() {
    let deep_qualified = format!("export type T = A{};", ".B".repeat(8_000));
    let err = Modules::precompile(&deep_qualified, "qualified.ts", true)
        .expect_err("8,000-deep TSQualifiedName must be refused by AST depth guard");
    let diag = err.diagnostic().expect("parse diagnostic");
    assert_eq!(diag.kind, DiagnosticKind::ParseError);
    assert!(
        diag.message_lossy()
            .contains("nested more than 2000 levels deep"),
        "{}",
        diag.message_lossy()
    );

    let deep_namespace = format!("declare namespace A{} {{}}", ".B".repeat(3_000));
    let err = Modules::precompile(&deep_namespace, "namespace.ts", true)
        .expect_err("3,000-deep dotted TSNamespaceDeclaration must be refused by AST depth guard");
    let diag = err.diagnostic().expect("parse diagnostic");
    assert_eq!(diag.kind, DiagnosticKind::ParseError);
    assert!(
        diag.message_lossy()
            .contains("nested more than 2000 levels deep"),
        "{}",
        diag.message_lossy()
    );

    let modules = Modules::new(
        MemoryLoader::new()
            .with_ts("qualified.ts", deep_qualified)
            .with_ts("namespace.ts", deep_namespace),
    );
    for (specifier, label) in [
        ("./qualified.ts", "TSQualifiedName"),
        ("./namespace.ts", "TSNamespaceDeclaration"),
    ] {
        let err = modules
            .prepare_entry(
                &format!("import \"{specifier}\"; return 1;"),
                "entry.ts",
                true,
            )
            .expect_err(&format!("deep {label} import must be refused"));
        let diag = err.diagnostic().expect("parse diagnostic");
        assert_eq!(diag.kind, DiagnosticKind::ParseError);
        assert!(
            diag.message_lossy()
                .contains("nested more than 2000 levels deep"),
            "{}",
            diag.message_lossy()
        );
    }
}

#[test]
fn line_one_exported_function_reports_the_exact_column() {
    let dir = TempDir::new("lines-line1-export");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new().with_source("line1.js", "export function f() { return null.x; }\n"),
        ),
        dir.path(),
    );

    let diagnostic = bench.failed("import { f } from \"./line1.js\"; return f();");
    assert_eq!(diagnostic.location, Some((1, 30)));
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("at f (line1.js:1:30)"),
        "the exported function's frame is exact: {message}"
    );

    assert_eq!(
        bench.ok("import { f } from \"./line1.js\"; return f.toString();"),
        json!("function f() { return null.x; }")
    );
}

#[test]
fn line_one_parse_error_names_the_exact_module_column() {
    let dir = TempDir::new("lines-line1-parse");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("bad.js", "const = ;\n")),
        dir.path(),
    );
    let diagnostic = bench.failed("import \"./bad.js\";");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((1, 7)));
    assert!(
        diagnostic.message_lossy().contains("bad.js:1:7"),
        "message: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn line_one_lowering_and_compiler_errors_name_the_exact_column() {
    let dir = TempDir::new("lines-line1-compile");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_ts("enums.ts", "export enum Color { Red }\n")
                .with_source(
                    "duplicated.js",
                    "export function f() {} export function f() {}\n",
                ),
        ),
        dir.path(),
    );

    let unsupported = bench.failed_ts("import { Color } from \"./enums.ts\"; return Color.Red;");
    assert_eq!(unsupported.kind, DiagnosticKind::UnsupportedSyntax);
    assert_eq!(unsupported.location, Some((1, 8)));
    assert!(
        unsupported.message_lossy().contains("enums.ts:1:8"),
        "message: {}",
        unsupported.message_lossy()
    );

    let duplicated = bench.failed("import { f } from \"./duplicated.js\"; return f();");
    assert_eq!(duplicated.kind, DiagnosticKind::ParseError);
    assert_eq!(duplicated.location, Some((1, 17)));
    assert!(
        duplicated.message_lossy().contains("duplicated.js:1:17"),
        "message: {}",
        duplicated.message_lossy()
    );
}

#[test]
fn line_one_stack_frames_are_exact_across_two_modules() {
    let dir = TempDir::new("lines-line1-stack");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("b.js", "export function boom() { return null.x; }\n")
                .with_source(
                    "a.js",
                    "import { boom } from \"./b.js\"; export function a() { return boom(); }\n",
                ),
        ),
        dir.path(),
    );
    let diagnostic = bench.failed("import { a } from \"./a.js\"; return a();");
    assert_eq!(diagnostic.location, Some((1, 33)));
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("at boom (b.js:1:33)"),
        "the leaf frame is exact: {message}"
    );
    assert!(
        message.contains("at a (a.js:1:61)"),
        "the caller frame is exact: {message}"
    );
}

#[test]
fn line_one_export_default_and_import_columns_are_exact() {
    let dir = TempDir::new("lines-line1-default");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("default.js", "export default null.x;\n")
                .with_source("leaf.js", "export const a = 1;\n")
                .with_source(
                    "mixed.js",
                    "import { a } from \"./leaf.js\"; export function f() { return null.x; }\n",
                ),
        ),
        dir.path(),
    );

    let default = bench.failed("import d from \"./default.js\"; return d;");
    assert_eq!(default.location, Some((1, 16)));
    assert!(
        default.message_lossy().contains("default.js:1:16"),
        "message: {}",
        default.message_lossy()
    );

    let mixed = bench.failed("import { f } from \"./mixed.js\"; return f();");
    assert_eq!(mixed.location, Some((1, 61)));
    assert!(
        mixed.message_lossy().contains("mixed.js:1:61"),
        "message: {}",
        mixed.message_lossy()
    );
}

#[test]
fn line_one_lowered_entry_reports_its_exact_column() {
    let dir = TempDir::new("lines-line1-entry");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("leaf.js", "export const a = 1;\n")),
        dir.path(),
    );
    let diagnostic = bench.failed("import { a } from \"./leaf.js\"; return null.x;");
    assert_eq!(diagnostic.location, Some((1, 39)));
    assert!(
        diagnostic.message_lossy().contains("<program>:1:39"),
        "message: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn lines_from_two_on_keep_their_exact_columns() {
    let dir = TempDir::new("lines-line1-later");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "later.js",
            "export function boom() {\n  return null.x;\n}\n",
        )),
        dir.path(),
    );
    let diagnostic = bench.failed("import { boom } from \"./later.js\"; return boom();");
    assert_eq!(diagnostic.location, Some((2, 10)));
    assert!(
        diagnostic
            .message_lossy()
            .contains("at boom (later.js:2:10)"),
        "message: {}",
        diagnostic.message_lossy()
    );
}
// =================================================================================================================
// 12. Import attributes and JSON modules
// =================================================================================================================

#[test]
fn a_json_attribute_never_runs_a_javascript_module_as_javascript() {
    let dir = TempDir::new("json-js-as-json");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';")),
        dir.path(),
    );

    let diagnostic = bench.failed("import x from './a.js' with { type: 'json' };\nreturn x;");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((1, 1)));
    let message = diagnostic.message_lossy();
    assert!(
        message.starts_with("SyntaxError: Invalid JSON in \"a.js\""),
        "message: {message}"
    );
    assert!(
        !message.contains("loaded-as-js"),
        "the JavaScript text must never have run: {message}"
    );
}

#[test]
fn a_static_unsupported_type_attribute_reports_its_exact_location() {
    let dir = TempDir::new("json-static-css");
    let (loader, modules) = tracking(TrackingLoader::new(
        MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';"),
    ));
    let bench = module_bench(modules, dir.path());

    let diagnostic = bench.failed("import y from './a.js' with { type: 'css' };");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((1, 31)));
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("Unsupported import attribute 'type: css' on './a.js'."),
        "message: {message}"
    );
    assert!(
        loader.calls().is_empty(),
        "a refused attribute must be rejected before anything is loaded"
    );
}

#[test]
fn a_static_unknown_attribute_reports_its_exact_location() {
    let dir = TempDir::new("json-static-foo");
    let (loader, modules) = tracking(TrackingLoader::new(
        MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';"),
    ));
    let bench = module_bench(modules, dir.path());

    let diagnostic = bench.failed("import z from './a.js' with { foo: 'bar' };");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((1, 31)));
    let message = diagnostic.message_lossy();
    assert!(
        message.contains("Unsupported import attribute 'foo' on './a.js'."),
        "message: {message}"
    );
    assert!(
        loader.calls().is_empty(),
        "a refused attribute must be rejected before anything is loaded"
    );
}

#[test]
fn a_dynamic_json_attribute_on_a_javascript_module_rejects_without_running_it() {
    let dir = TempDir::new("json-dynamic-js");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "counter.js",
                    "export let count = 0;\nexport function bump() { count++; }",
                )
                .with_source(
                    "a.js",
                    "import { bump } from './counter.js';\nbump();\nexport default 'loaded-as-js';",
                ),
        ),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            import { count } from "./counter.js";
            let name = "resolved";
            try {
              await import("./a.js", { with: { type: "json" } });
            } catch (e) {
              name = e.name;
            }
            return [name, count];
            "#),
        json!(["SyntaxError", 0])
    );
}

#[test]
fn a_dynamic_unsupported_type_attribute_rejects_without_loading() {
    let dir = TempDir::new("json-dynamic-css");
    let (loader, modules) = tracking(TrackingLoader::new(
        MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';"),
    ));
    let bench = module_bench(modules, dir.path());

    assert_eq!(
        bench.ok(r#"
            let result = "resolved";
            try {
              await import("./a.js", { with: { type: "css" } });
            } catch (e) {
              result = [e.name, e.message];
            }
            return result;
            "#),
        json!([
            "TypeError",
            "Unsupported import attribute 'type: css' on './a.js'."
        ])
    );
    assert!(
        loader.calls().is_empty(),
        "the loader must never see a specifier whose attributes were refused"
    );
}

#[test]
fn a_dynamic_unknown_attribute_rejects_without_loading() {
    let dir = TempDir::new("json-dynamic-foo");
    let (loader, modules) = tracking(TrackingLoader::new(
        MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';"),
    ));
    let bench = module_bench(modules, dir.path());

    assert_eq!(
        bench.ok(r#"
            let result = "resolved";
            try {
              await import("./a.js", { with: { foo: "bar" } });
            } catch (e) {
              result = [e.name, e.message];
            }
            return result;
            "#),
        json!([
            "TypeError",
            "Unsupported import attribute 'foo' on './a.js'."
        ])
    );
    assert!(
        loader.calls().is_empty(),
        "the loader must never see a specifier whose attributes were refused"
    );
}

// ---- static forms and their edge cases --------------------------------------------------------------------------

#[test]
fn json_reexports_cover_default_namespace_and_star_forms() {
    let dir = TempDir::new("json-reexports");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("data.json", "{\"a\":1,\"b\":[2,3]}")
                .with_source(
                    "re_default.js",
                    "export { default as cfg } from \"./data.json\" with { type: \"json\" };",
                )
                .with_source(
                    "re_ns.js",
                    "export * as cfgNs from \"./data.json\" with { type: \"json\" };",
                )
                .with_source(
                    "re_star.js",
                    "export * from \"./data.json\" with { type: \"json\" };",
                ),
        ),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            import { cfg } from "./re_default.js";
            import { cfgNs } from "./re_ns.js";
            import * as star from "./re_star.js";
            return [
              cfg,
              Object.keys(star),
              cfgNs.default,
              Object.prototype.toString.call(cfgNs),
              Object.isSealed(cfgNs)
            ];
            "#),
        json!([
            {"a": 1, "b": [2, 3]},
            [],
            {"a": 1, "b": [2, 3]},
            "[object Module]",
            true
        ])
    );
}

#[test]
fn json_reexport_errors_report_exact_locations_and_names() {
    let dir = TempDir::new("json-reexport-errors");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("a.js", "export const a = 1;")
                .with_source("data.json", "{\"a\":1}"),
        ),
        dir.path(),
    );

    let unknown = bench.failed("export * from './a.js' with { foo: 'bar' };");
    assert_eq!(unknown.kind, DiagnosticKind::ParseError);
    assert_eq!(unknown.location, Some((1, 31)));
    assert!(
        unknown
            .message_lossy()
            .contains("Unsupported import attribute 'foo' on './a.js'."),
        "message: {}",
        unknown.message_lossy()
    );

    let bad_type = bench.failed("export { a } from './a.js' with { type: 'css' };");
    assert_eq!(bad_type.kind, DiagnosticKind::ParseError);
    assert_eq!(bad_type.location, Some((1, 35)));
    assert!(
        bad_type
            .message_lossy()
            .contains("Unsupported import attribute 'type: css' on './a.js'."),
        "message: {}",
        bad_type.message_lossy()
    );

    let bad_export = bench.failed("export { a } from './data.json' with { type: 'json' };");
    assert_eq!(bad_export.kind, DiagnosticKind::ParseError);
    assert_eq!(bad_export.location, Some((1, 10)));
    assert!(
        bad_export
            .message_lossy()
            .contains("JSON module './data.json' does not provide an export named 'a'."),
        "message: {}",
        bad_export.message_lossy()
    );
}

#[test]
fn json_imports_allow_default_side_effect_and_string_literal_keys() {
    let dir = TempDir::new("json-import-forms");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("data.json", "{\"value\":7}")
                .with_source("bad.json", "{\"value\":}"),
        ),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            import { default as cfg } from "./data.json" with { type: "json" };
            import "./data.json" with { type: "json" };
            import strKey from "./data.json" with { "type": "json" };
            return [cfg.value, strKey.value];
            "#),
        json!([7, 7])
    );

    let diagnostic = bench.failed("import './bad.json' with { type: 'json' };");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert!(
        diagnostic
            .message_lossy()
            .contains("Invalid JSON in \"bad.json\""),
        "a side-effect JSON import still validates its text: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn a_json_import_naming_a_non_default_export_is_rejected() {
    let dir = TempDir::new("json-named-import");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"a\":1}")),
        dir.path(),
    );

    let diagnostic = bench.failed("import { a } from './data.json' with { type: 'json' };");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((1, 10)));
    assert!(
        diagnostic
            .message_lossy()
            .contains("JSON module './data.json' does not provide an export named 'a'."),
        "message: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn duplicate_import_attribute_keys_are_rejected_at_the_first_occurrence() {
    let dir = TempDir::new("json-duplicates");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 1;")),
        dir.path(),
    );

    // The parser reports the repeated key at the first place the key appeared, and names it exactly.
    let plain = bench.failed("import x from './a.js' with { type: 'json', type: 'json' };");
    assert_eq!(plain.kind, DiagnosticKind::ParseError);
    assert_eq!(plain.location, Some((1, 31)));
    assert!(
        plain
            .message_lossy()
            .contains("Duplicate import attribute key `type`"),
        "message: {}",
        plain.message_lossy()
    );

    let quoted = bench.failed("import x from './a.js' with { \"type\": 'json', type: 'json' };");
    assert_eq!(quoted.kind, DiagnosticKind::ParseError);
    assert_eq!(quoted.location, Some((1, 31)));
    assert!(
        quoted
            .message_lossy()
            .contains("Duplicate import attribute key `type`"),
        "message: {}",
        quoted.message_lossy()
    );
}

#[test]
fn the_legacy_assert_clause_is_rejected() {
    let dir = TempDir::new("json-assert");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 1;")),
        dir.path(),
    );

    let diagnostic = bench.failed("import x from './a.js' assert { type: 'json' };");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert!(
        diagnostic
            .message_lossy()
            .contains("Import assertions (`assert`)"),
        "message: {}",
        diagnostic.message_lossy()
    );
}

#[test]
fn an_empty_with_clause_keeps_a_javascript_import() {
    let dir = TempDir::new("json-empty-with");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';")),
        dir.path(),
    );

    assert_eq!(
        bench.ok("import x from './a.js' with {};\nreturn x;"),
        json!("loaded-as-js")
    );
}

#[test]
fn typescript_erases_type_only_imports_with_attributes_without_loading() {
    let dir = TempDir::new("json-ts-erased");
    let (loader, modules) = tracking(TrackingLoader::new(MemoryLoader::new()));
    let bench = module_bench(modules, dir.path());

    assert_eq!(
        bench.ok_ts(
            r#"
            import type x from "./data.json" with { type: "json" };
            import type { T } from "./a.ts" with { "resolution-mode": "import" };
            return "erased";
            "#
        ),
        json!("erased")
    );
    assert!(
        loader.calls().is_empty(),
        "a type-only import must never reach the loader"
    );
}

#[test]
fn typescript_mixes_type_and_default_specifiers_on_a_json_import() {
    let dir = TempDir::new("json-ts-mixed");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"value\":5}")),
        dir.path(),
    );

    assert_eq!(
        bench.ok_ts(
            "import { type T, default as cfg } from \"./data.json\" with { type: \"json\" };\nreturn cfg.value;"
        ),
        json!(5)
    );
}

// ---- dynamic forms and options edge cases -----------------------------------------------------------------------

#[test]
fn dynamic_import_accepts_undefined_and_empty_options() {
    let dir = TempDir::new("json-dynamic-options");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';")),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            const one = await import("./a.js", undefined);
            const two = await import("./a.js", {});
            const three = await import("./a.js", { with: undefined });
            const four = await import("./a.js", { with: {} });
            const five = await import("./a.js", { with: {} },);
            return [one.default, two.default, three.default, four.default, five.default];
            "#),
        json!([
            "loaded-as-js",
            "loaded-as-js",
            "loaded-as-js",
            "loaded-as-js",
            "loaded-as-js"
        ])
    );
}

#[test]
fn dynamic_import_bad_options_reject_as_promises_with_type_errors() {
    let dir = TempDir::new("json-dynamic-bad-options");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';")),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            const results = [];
            let syncThrew = false;
            try {
              results.push(import("./a.js", 42));
              results.push(import("./a.js", null));
              results.push(import("./a.js", true));
              results.push(import("./a.js", "json"));
              results.push(import("./a.js", { with: 42 }));
              results.push(import("./a.js", { with: null }));
              results.push(import("./a.js", { with: { type: 123 } }));
              results.push(import("./a.js", { with: { foo: "bar", baz: 123 } }));
            } catch (e) {
              syncThrew = true;
            }
            const allPromises = results.every((p) => p instanceof Promise);
            let allTypeErrors = true;
            for (const p of results) {
              try {
                await p;
                allTypeErrors = false;
              } catch (e) {
                if (!(e instanceof TypeError)) allTypeErrors = false;
              }
            }
            return [syncThrew, allPromises, allTypeErrors, results.length];
            "#),
        json!([false, true, true, 8])
    );
}

#[test]
fn dynamic_import_throwing_getters_and_symbols_reject_as_promises() {
    let dir = TempDir::new("json-dynamic-getters");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default 'loaded-as-js';")),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            const results = [];
            let syncThrew = false;
            try {
              results.push(import("./a.js", { get with() { throw new Error("with-getter"); } }));
              results.push(import("./a.js", { with: { get type() { throw new Error("type-getter"); } } }));
              results.push(import(Symbol.iterator, { with: { type: "json" } }));
              results.push(import(Symbol.iterator, {}));
            } catch (e) {
              syncThrew = true;
            }
            const allPromises = results.every((p) => p instanceof Promise);
            const failures = [];
            for (const p of results) {
              try {
                await p;
                failures.push("resolved");
              } catch (e) {
                failures.push(e.name + ":" + e.message);
              }
            }
            return [syncThrew, allPromises, failures];
            "#),
        json!([
            false,
            true,
            [
                "Error:with-getter",
                "Error:type-getter",
                "TypeError:Cannot convert a Symbol value to a string",
                "TypeError:Cannot convert a Symbol value to a string"
            ]
        ])
    );
}

#[test]
fn a_dynamic_json_namespace_is_sealed_and_only_exposes_default() {
    let dir = TempDir::new("json-dynamic-namespace");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"a\":1}")),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            const ns = await import("./data.json", { with: { type: "json" } });
            let writeThrew = false;
            try { ns.default = 1; } catch (e) { writeThrew = e instanceof TypeError; }
            return [
              Object.keys(ns),
              ns.default,
              Object.isSealed(ns),
              Object.prototype.toString.call(ns),
              writeThrew,
              Symbol.toStringTag in ns
            ];
            "#),
        json!([
            ["default"],
            {"a": 1},
            true,
            "[object Module]",
            true,
            true
        ])
    );
}

#[test]
fn dynamic_json_parsing_ignores_a_tampered_global_json_parse() {
    let dir = TempDir::new("json-parse-tamper");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"a\":1,\"b\":2}")),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            const saved = JSON.parse;
            JSON.parse = () => "hijacked";
            try {
              const ns = await import("./data.json", { with: { type: "json" } });
              return [ns.default.a, ns.default.b, JSON.parse("0")];
            } finally {
              JSON.parse = saved;
            }
            "#),
        json!([1, 2, "hijacked"])
    );
}

// ---- valid JSON values through both loaders ---------------------------------------------------------------------

/// Every JSON value shape a JSON module must carry, by file name.
fn json_shape_files() -> Vec<(&'static str, String)> {
    vec![
        ("obj.json", String::from(r#"{"a":1,"b":[2,{"c":3}]}"#)),
        ("arr.json", String::from("[1,2,{\"n\":3}]")),
        ("str.json", String::from("\"hello\"")),
        ("num.json", String::from("42")),
        ("yes.json", String::from("true")),
        ("no.json", String::from("false")),
        ("nil.json", String::from("null")),
        ("uni.json", String::from(r#""caf\u00e9 \ud83d\ude80""#)),
        ("big.json", String::from("1e500")),
        (
            "proto.json",
            String::from(r#"{"__proto__":{"polluted":true},"safe":1}"#),
        ),
        ("sep.json", String::from("\"a\u{2028}b\u{2029}c\"")),
    ]
}

/// The entry that reads every JSON shape statically and two of them dynamically.
fn json_shape_entry() -> &'static str {
    r#"
    import obj from "./obj.json" with { type: "json" };
    import arr from "./arr.json" with { type: "json" };
    import str from "./str.json" with { type: "json" };
    import num from "./num.json" with { type: "json" };
    import yes from "./yes.json" with { type: "json" };
    import no from "./no.json" with { type: "json" };
    import nil from "./nil.json" with { type: "json" };
    import uni from "./uni.json" with { type: "json" };
    import big from "./big.json" with { type: "json" };
    import proto from "./proto.json" with { type: "json" };
    import sep from "./sep.json" with { type: "json" };
    const dynObj = (await import("./obj.json", { with: { type: "json" } })).default;
    const dynStr = (await import("./str.json", { with: { type: "json" } })).default;
    return [
      obj.a, obj.b[1].c, arr.length, arr[2].n, str, num === 42, yes, no, nil === null,
      uni, big === Infinity,
      Object.prototype.hasOwnProperty.call(proto, "__proto__"), proto.safe,
      Object.prototype.polluted === undefined,
      Object.getPrototypeOf(proto) === Object.prototype,
      sep, dynObj === obj, dynStr === str
    ];
    "#
}

fn json_shape_expected() -> Value {
    json!([
        1,
        3,
        3,
        3,
        "hello",
        true,
        true,
        false,
        true,
        "café 🚀",
        true,
        true,
        1,
        true,
        true,
        "a\u{2028}b\u{2029}c",
        true,
        true
    ])
}

#[test]
fn json_modules_parse_every_value_shape_on_memory() {
    let dir = TempDir::new("json-shapes-memory");
    let loader = MemoryLoader::new();
    for (name, code) in json_shape_files() {
        loader.insert_source(name, code);
    }
    let bench = module_bench(Modules::new(loader), dir.path());

    assert_eq!(bench.ok(json_shape_entry()), json_shape_expected());
}

#[test]
fn json_modules_parse_every_value_shape_on_disk() {
    let dir = TempDir::new("json-shapes-disk");
    let root = dir.join("root");
    for (name, code) in json_shape_files() {
        dir.write(&format!("root/{name}"), &code);
    }
    let bench = module_bench(Modules::new(FsLoader::in_root(&root)), &root);

    assert_eq!(bench.ok(json_shape_entry()), json_shape_expected());
}

#[test]
fn a_static_json_namespace_is_sealed_read_only_and_tagged() {
    let dir = TempDir::new("json-static-namespace");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"a\":1}")),
        dir.path(),
    );

    assert_eq!(
        bench.ok(r#"
            import * as ns from "./data.json" with { type: "json" };
            let writeThrew = false;
            try { ns.default = 1; } catch (e) { writeThrew = e instanceof TypeError; }
            return [
              ns.default,
              Object.isSealed(ns),
              Object.prototype.toString.call(ns),
              writeThrew,
              Object.keys(ns)
            ];
            "#),
        json!([
            {"a": 1},
            true,
            "[object Module]",
            true,
            ["default"]
        ])
    );
}

#[test]
fn json_modules_share_identity_within_a_run_and_isolate_across_runs() {
    let dir = TempDir::new("json-identity");
    let read = r#"
        import * as staticA from "./data.json" with { type: "json" };
        import * as staticB from "./data.json" with { type: "json" };
        const dynC = await import("./data.json", { with: { type: "json" } });
        const same = staticA === staticB && staticB === dynC;
        return [same, staticA.default.count];
    "#;
    let mutate = r#"
        import * as staticA from "./data.json" with { type: "json" };
        import * as staticB from "./data.json" with { type: "json" };
        const dynC = await import("./data.json", { with: { type: "json" } });
        const same = staticA === staticB && staticB === dynC;
        staticA.default.count = 999;
        return [same, staticA.default.count];
    "#;

    let memory = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"count\":1}")),
        dir.path(),
    );
    assert_eq!(memory.ok(mutate), json!([true, 999]));
    assert_eq!(memory.ok(read), json!([true, 1]));

    let root = dir.join("root");
    dir.write("root/data.json", "{\"count\":1}");
    let disk = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    assert_eq!(disk.ok(mutate), json!([true, 999]));
    assert_eq!(disk.ok(read), json!([true, 1]));
}

#[test]
fn json_text_without_an_attribute_is_not_a_javascript_module() {
    let dir = TempDir::new("json-without-attribute");
    let static_entry = "import cfg from \"./data.json\"; return cfg;";
    let dynamic_entry =
        "try { await import(\"./data.json\"); return \"resolved\"; } catch (e) { return e.name; }";

    let memory = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "{\"a\": 1}")),
        dir.path(),
    );
    let diagnostic = memory.failed(static_entry);
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(memory.ok(dynamic_entry), json!("SyntaxError"));

    let root = dir.join("root");
    dir.write("root/data.json", "{\"a\": 1}");
    let disk = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    let diagnostic = disk.failed(static_entry);
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(disk.ok(dynamic_entry), json!("SyntaxError"));
}

#[test]
fn a_leading_byte_order_mark_is_invalid_json_like_json_parse() {
    let dir = TempDir::new("json-bom");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("data.json", "\u{feff}{\"a\": 1}")),
        dir.path(),
    );

    let diagnostic =
        bench.failed("import cfg from \"./data.json\" with { type: \"json\" }; return cfg;");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((1, 1)));
    assert!(
        diagnostic
            .message_lossy()
            .contains("Invalid JSON in \"data.json\""),
        "message: {}",
        diagnostic.message_lossy()
    );

    assert_eq!(
        bench.ok(
            "try { await import(\"./data.json\", { with: { type: \"json\" } }); return \"resolved\"; } catch (e) { return e.name; }"
        ),
        json!("SyntaxError")
    );

    assert_eq!(
        bench.ok(r#"try { JSON.parse("\uFEFF{\"a\": 1}"); return "parsed"; } catch (e) { return e.name; }"#),
        json!("SyntaxError")
    );
}

// ---- cache isolation and loaders --------------------------------------------------------------------------------

#[test]
fn a_javascript_module_imported_first_as_json_does_not_collide_in_the_cache() {
    let dir = TempDir::new("json-cache-isolation");
    let entry = r#"
        import a from "./a.js";
        let name = "resolved";
        try {
          await import("./a.js", { with: { type: "json" } });
        } catch (e) {
          name = e.name;
        }
        return [a, name];
    "#;

    let memory = module_bench(
        Modules::new(MemoryLoader::new().with_source("a.js", "export default \"js-value\";")),
        dir.path(),
    );
    assert_eq!(memory.ok(entry), json!(["js-value", "SyntaxError"]));

    let root = dir.join("root");
    dir.write("root/a.js", "export default \"js-value\";");
    let disk = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    assert_eq!(disk.ok(entry), json!(["js-value", "SyntaxError"]));
}

#[test]
fn a_dual_valid_file_keeps_separate_javascript_and_json_caches() {
    let dir = TempDir::new("json-dual-valid");
    let entry = r#"
        import * as jsNs from "./val.json";
        import jsonVal from "./val.json" with { type: "json" };
        return [Object.keys(jsNs), jsonVal];
    "#;

    let memory = module_bench(
        Modules::new(MemoryLoader::new().with_source("val.json", "\"hello\"")),
        dir.path(),
    );
    assert_eq!(memory.ok(entry), json!([[], "hello"]));

    let root = dir.join("root");
    dir.write("root/val.json", "\"hello\"");
    let disk = module_bench(Modules::new(FsLoader::in_root(&root)), &root);
    assert_eq!(disk.ok(entry), json!([[], "hello"]));
}

#[test]
fn fs_loader_json_cache_hits_and_invalidates_on_a_changed_file() {
    let dir = TempDir::new("json-fs-cache");
    let entry = "import cfg from \"./data.json\" with { type: \"json\" }; return cfg.value;";

    // A direct JSON import: read once, hit while unchanged, read again after an edit.
    let direct_root = dir.join("direct");
    dir.write("direct/data.json", "{\"value\":1}");
    let loader = FsLoader::in_root(&direct_root);
    let bench = module_bench(Modules::new(loader.clone()), &direct_root);
    assert_eq!(bench.ok(entry), json!(1));
    let misses = loader.cache_misses();
    let hits = loader.cache_hits();
    assert!(misses >= 1, "the first run reads the JSON file");
    assert_eq!(hits, 0, "nothing was cached yet");

    assert_eq!(bench.ok(entry), json!(1));
    assert!(
        loader.cache_hits() > hits,
        "an unchanged JSON file is a cache hit"
    );
    assert_eq!(
        loader.cache_misses(),
        misses,
        "an unchanged JSON file is not read again"
    );

    dir.write("direct/data.json", "{\"value\":2222}");
    assert_eq!(bench.ok(entry), json!(2222));
    assert!(
        loader.cache_misses() > misses,
        "an edited JSON file is read again"
    );

    // A JSON file reached through a JavaScript module: editing it invalidates both.
    let transitive_root = dir.join("transitive");
    dir.write("transitive/data.json", "{\"value\":1}");
    dir.write(
        "transitive/b.js",
        "import cfg from \"./data.json\" with { type: \"json\" };\nexport const value = cfg.value;",
    );
    let loader = FsLoader::in_root(&transitive_root);
    let bench = module_bench(Modules::new(loader.clone()), &transitive_root);
    let entry = "import { value } from \"./b.js\"; return value;";
    assert_eq!(bench.ok(entry), json!(1));
    let misses = loader.cache_misses();
    let hits = loader.cache_hits();
    assert!(misses >= 2, "the JavaScript module and its JSON both load");

    assert_eq!(bench.ok(entry), json!(1));
    assert!(loader.cache_hits() > hits);
    assert_eq!(loader.cache_misses(), misses);

    dir.write("transitive/data.json", "{\"value\":3333}");
    assert_eq!(bench.ok(entry), json!(3333));
    assert!(
        loader.cache_misses() > misses,
        "an edited transitive JSON file invalidates its importer too"
    );
}

#[test]
fn memory_loader_json_invalidates_on_a_new_source() {
    let dir = TempDir::new("json-memory-invalidate");
    let loader = MemoryLoader::new().with_source("data.json", "{\"value\":1}");
    let bench = module_bench(Modules::new(loader.clone()), dir.path());
    let static_entry = "import cfg from \"./data.json\" with { type: \"json\" }; return cfg.value;";
    let dynamic_entry = "const m = await import(\"./data.json\", { with: { type: \"json\" } }); return m.default.value;";

    assert_eq!(bench.ok(static_entry), json!(1));
    loader.insert_source("data.json", "{\"value\":2}");
    assert_eq!(bench.ok(static_entry), json!(2));

    assert_eq!(bench.ok(dynamic_entry), json!(2));
    loader.insert_source("data.json", "{\"value\":3}");
    assert_eq!(bench.ok(dynamic_entry), json!(3));
}

#[test]
fn json_modules_enforce_max_source_bytes_statically_and_dynamically() {
    let dir = TempDir::new("json-limits");
    let limit = 512;
    let head = "{\"v\":1}";
    let exact = format!("{head}{}", " ".repeat(limit - head.len()));
    let over = format!("{head}{}", " ".repeat(limit + 1 - head.len()));
    assert_eq!(exact.len(), limit);
    assert_eq!(over.len(), limit + 1);

    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("exact.json", exact)
                .with_source("over.json", over),
        )
        .with_limits(small_limits(limit)),
        dir.path(),
    );

    assert_eq!(
        bench.ok("import cfg from \"./exact.json\" with { type: \"json\" }; return cfg.v;"),
        json!(1)
    );
    assert_eq!(
        bench.ok(
            "const m = await import(\"./exact.json\", { with: { type: \"json\" } }); return m.default.v;"
        ),
        json!(1)
    );

    let diagnostic =
        bench.failed("import cfg from \"./over.json\" with { type: \"json\" }; return cfg.v;");
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(
        diagnostic.message_lossy(),
        format!("Program is larger than {limit} bytes.")
    );
    assert_eq!(diagnostic.location, None);

    assert_eq!(
        bench.ok(
            "try { await import(\"./over.json\", { with: { type: \"json\" } }); return \"resolved\"; } catch (e) { return [e.name, e.message.includes(\"larger than 512 bytes\")]; }"
        ),
        json!(["Error", true])
    );
}

#[test]
fn json_imports_of_host_modules_fail_cleanly() {
    let dir = TempDir::new("json-host-module");
    let bench = module_bench(Modules::new(MemoryLoader::new()), dir.path());

    let diagnostic =
        bench.failed("import fs from 'std:fs' with { type: 'json' }; return typeof fs.write;");
    assert_eq!(diagnostic.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        diagnostic
            .message_lossy()
            .contains("Cannot import host module \"std:fs\" as JSON."),
        "message: {}",
        diagnostic.message_lossy()
    );

    assert_eq!(
        bench.ok(
            "try { await import('std:fs', { with: { type: 'json' } }); return 'resolved'; } catch (e) { return [e.name, e.message]; }"
        ),
        json!(["Error", "Cannot import host module \"std:fs\" as JSON."])
    );
}

#[test]
fn json_imports_of_precompiled_modules_and_host_values_fail_cleanly() {
    let dir = TempDir::new("json-precompiled-value");
    let pre = Modules::precompile("export default 1;", "pre.js", false).expect("precompiles");
    let module = CompiledModule::from_bytes(&pre.bytes).expect("the bytes decode");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_compiled("pre.js", module, pre.has_tla)),
        dir.path(),
    );

    let diagnostic =
        bench.failed("import pre from \"./pre.js\" with { type: \"json\" }; return pre;");
    assert_eq!(diagnostic.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        diagnostic
            .message_lossy()
            .contains("Cannot import precompiled module \"pre.js\" as JSON."),
        "message: {}",
        diagnostic.message_lossy()
    );
    assert_eq!(
        bench.ok(
            "try { await import(\"./pre.js\", { with: { type: \"json\" } }); return 'resolved'; } catch (e) { return [e.name, e.message]; }"
        ),
        json!(["Error", "Cannot import precompiled module \"pre.js\" as JSON."])
    );

    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_value("@host/value", HostValue::from("held"))),
        dir.path(),
    );
    let diagnostic = bench.failed("import v from '@host/value' with { type: 'json' }; return v;");
    assert_eq!(diagnostic.kind, DiagnosticKind::ExecutionFailure);
    assert!(
        diagnostic
            .message_lossy()
            .contains("Cannot import host value module \"@host/value\" as JSON."),
        "message: {}",
        diagnostic.message_lossy()
    );
    assert_eq!(
        bench.ok(
            "try { await import('@host/value', { with: { type: 'json' } }); return 'resolved'; } catch (e) { return [e.name, e.message]; }"
        ),
        json!(["Error", "Cannot import host value module \"@host/value\" as JSON."])
    );
}

// ---- durability -------------------------------------------------------------------------------------------------

/// Runs a top-level-await module that imports JSON until `hostDouble` is pending, and saves the state.
fn suspend_json_tla_run(
    bench: &Bench,
    gate: &Gate,
    attempts: &Arc<AtomicU32>,
) -> (Runtime, Snapshot) {
    let runtime = base_runtime(bench)
        .globals({
            let gate = gate.clone();
            let attempts = attempts.clone();
            move |_| {
                let gate = gate.clone();
                let attempts = attempts.clone();
                let host_double = HostFunction::new_async(move |args, _| {
                    gate.mark();
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let value = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                    async move {
                        if attempt == 0 {
                            // The first attempt never settles: the run has to be suspended and resumed.
                            std::future::pending::<()>().await;
                        }
                        Ok(HostValue::Number(value * 2.0))
                    }
                })
                .idempotent();
                vec![("hostDouble".to_owned(), HostValue::from(host_double))]
            }
        })
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let entry = bench
        .modules
        .prepare_entry(
            "import { cfg, result, again } from \"./tla_json.js\"; return [result, cfg === again, cfg.v];",
            "entry.js",
            false,
        )
        .expect("prepares");
    let compiled = entry.compile(&runtime).expect("compiles");
    let program = runtime.program(&compiled, &ProgramOptions::new().run_id("json-tla-suspend"));
    let state = suspend_to_snapshot(program, gate);
    (runtime, state)
}

#[test]
fn a_json_import_suspends_and_resumes_with_identity_intact() {
    let dir = TempDir::new("json-tla-suspend");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("data.json", "{\"v\":7}")
                .with_source(
                    "tla_json.js",
                    "import cfg from \"./data.json\" with { type: \"json\" };\n\
                     import again from \"./data.json\" with { type: \"json\" };\n\
                     export const result = await hostDouble(cfg.v);\n\
                     export { cfg, again };",
                ),
        ),
        dir.path(),
    );

    let gate = Gate::default();
    let attempts = Arc::new(AtomicU32::new(0));
    let (runtime, state) = suspend_json_tla_run(&bench, &gate, &attempts);
    assert_eq!(attempts.load(Ordering::SeqCst), 1, "the host call started");
    assert_eq!(resume_json(&runtime, &state), json!([14, true, 7]));
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "the idempotent host call ran again on resume"
    );
}

#[test]
fn a_session_round_trips_a_json_import() {
    let dir = TempDir::new("json-session");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new().with_source("data.json", "{\"value\":41,\"items\":[1,2]}"),
        ),
        dir.path(),
    );
    let entry = bench.prepare(
        "import cfg from \"./data.json\" with { type: \"json\" };\n\
         export function read() { return [cfg.value, cfg.items.length]; }",
        "entry.js",
        false,
    );
    assert_eq!(entry.static_imports, vec!["./data.json".to_owned()]);

    let runtime = limited(&bench);
    let compiled = entry.compile(&runtime).expect("compiles");
    let (mut session, start) = runtime.session(&compiled, &ProgramOptions::new());
    assert!(start.result.is_ok(), "the session's top level runs");

    let call = |session: &mut psychoscript::Session| ok_json(session.call("read", &[]));
    assert_eq!(call(&mut session), json!([41, 2]));

    let saved = session.save().expect("the session saves");
    let decoded = psychoscript::from_bytes(&psychoscript::to_bytes(&saved)).expect("reads back");
    let mut restored = runtime
        .restore_session(&decoded)
        .expect("the session restores");
    assert_eq!(call(&mut restored), json!([41, 2]));
}

#[test]
fn a_call_of_an_import_that_starts_a_statement_keeps_automatic_semicolon_insertion() {
    let dir = TempDir::new("asi-call");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source(
            "m.js",
            "export function a() { return 1 }\nexport function b() { return 2 }\nexport function t(s) { return s.raw[0] }",
        )),
        dir.path(),
    );
    // No semicolon after `a()`: a line can't go on with an identifier, so ASI ends the statement there and `b()`
    // is a statement of its own, as in Node and the reference.
    assert_eq!(
        bench.ok("import {a,b} from './m.js'\nconst x=a()\nb()\nreturn x\n"),
        json!(1)
    );
    // The same for a tagged template, a call that goes on (`b().toFixed`), and statement positions without braces.
    assert_eq!(
        bench.ok(
            "import {a,b,t} from './m.js'\nlet n = 0\nconst x=a()\nt`k`\nb().toFixed()\nif (x) b()\nelse n = 9\nfor (const i of [1]) b()\nreturn [x, n]\n"
        ),
        json!([1, 0])
    );
    // A call of an import that starts a statement after an assignment leaves the assignment alone.
    assert_eq!(
        bench.ok("import {a} from './m.js'\nlet v\nv = 0\na()\nreturn v\n"),
        json!(0)
    );
}

/// Every rewrite the lowering makes keeps the positions an error reports at those of the source as written: each case is
/// reported where the reference (`Runtime.execute`, which imports natively) reports it, and the throw across modules
/// where Node does (`m.mjs:2:55`, `main.mjs:3:15`).
#[test]
fn errors_on_lines_with_rewritten_imports_report_the_written_columns() {
    let dir = TempDir::new("lowered-positions");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source(
                    "m.js",
                    "export function a(v) { return v }\nexport function b() { return 2 }\nexport function t(s) { return s.raw[0] }",
                )
                .with_source("n.js", "export function a(v) { return v }")
                .with_source(
                    "x.js",
                    "import {a} from './n.js'\nexport function boom() { const v = a(1) + a(2); throw new Error('boom ' + v) }",
                )
                .with_source(
                    "d.js",
                    "export default function () { return 1 }; export const z = null.x",
                )
                .with_source("a.js", "import {b} from './b.js'\nexport const x = 1\n")
                .with_source(
                    "b.js",
                    "import {x} from './a.js'\nexport const b = 2; const k = 1 + x\n",
                ),
        ),
        dir.path(),
    );
    let at = |code: &str| {
        let d = bench.failed(code);
        let message = d.message_lossy();
        let frames: Vec<String> = message
            .lines()
            .skip(1)
            .map(|line| line.trim().to_owned())
            .collect();
        (d.location, frames)
    };
    for (code, line, column) in [
        // One rewritten call before the error.
        ("import {a} from './m.js'\nconst y = a(1) + null.x\n", 2, 18),
        // Several on one line: calls of two imports, three rewrites.
        (
            "import {a,b} from './m.js'\nconst y = a(1) + a(2) + b() + null.x\n",
            2,
            31,
        ),
        // A call that starts the statement after a line without a semicolon (`void 0,` before it).
        ("import {a} from './m.js'\nlet n = 1\na(null.x)\n", 3, 3),
        // The same call later in the statement (no prefix).
        (
            "import {a} from './m.js'\nlet n = 1\nn = a(1), null.x\n",
            3,
            11,
        ),
        // A statement over several lines, rewrites on each.
        (
            "import {a,b} from './m.js'\nconst y = a(1) +\n  b() + a(2) +\n  null.x\n",
            4,
            3,
        ),
        // Reads: a shorthand property and a plain reference.
        (
            "import {a} from './m.js'\nconst s = {a}, f = a; null.x\n",
            2,
            23,
        ),
        // A tagged template.
        ("import {t} from './m.js'\nconst k = t`x` + null.x\n", 2, 18),
        // A dynamic import, lowered to a call on the module runtime (Node: `x` at 39, `null` at 33).
        (
            "import {a} from './m.js'\nconst p = import('./m.js'), q = null.x\n",
            2,
            33,
        ),
        // After the import declaration it erases, on its own line (the reference's 39 with `'m'`, five
        // characters shorter than `'./m.js'`).
        ("import {a} from './m.js'; const y = a(1) + null.x\n", 1, 44),
    ] {
        let (location, frames) = at(code);
        assert_eq!(location, Some((line, column)), "{code:?}: {frames:?}");
        assert_eq!(
            frames.first().map(String::as_str),
            Some(format!("at <program>:{line}:{column}").as_str()),
            "{code:?}"
        );
    }
    // A throw inside an imported function that calls an import of its own: every frame at the written column.
    let (location, frames) = at("import {boom} from './x.js'\nlet n = 1\nconst y = n + boom()\n");
    assert_eq!(location, Some((2, 55)), "{frames:?}");
    assert_eq!(
        frames[..2],
        [
            "at boom (x.js:2:55)".to_owned(),
            "at <program>:3:15".to_owned()
        ],
        "{frames:?}"
    );
    // After `export default function`, which the lowering ends with a `;` (Node: `x` at 64, `null` at 59). The
    // entry's frame is its import declaration, not the load the lowering put in its prologue line.
    let (location, frames) = at("let n = 1; import z from './d.js'\n");
    assert_eq!(location, Some((1, 59)), "{frames:?}");
    assert_eq!(
        [frames[0].as_str(), frames[2].as_str()],
        ["at <anonymous> (d.js:1:59)", "at <program>:1:12"],
        "{frames:?}"
    );
    // A read of an export before it is initialized, in an import cycle: the export's getter is reported at its
    // declaration and the read where it is written (Node: `b.js:2:35`), each import at its declaration.
    let (location, frames) = at("\nimport {b} from './a.js'\n");
    assert_eq!(location, Some((2, 1)), "{frames:?}");
    assert_eq!(
        frames,
        [
            "at get (a.js:2:1)",
            "at <anonymous> (b.js:2:35)",
            "at sync (std:modules:195:5)",
            "at <anonymous> (a.js:1:1)",
            "at sync (std:modules:195:5)",
            "at <program>:2:1",
        ],
        "{frames:?}"
    );
}

/// A semantic parse error in lowered code shows the written source in its code frame: the written line and a caret
/// under the written column, matching the reported location, never the lowered identifiers.
#[test]
fn lowered_parse_errors_show_the_written_line_and_column_in_their_code_frame() {
    let dir = TempDir::new("lowered-parse-frame");
    let dep = "export function a(v) { return v }";
    fn assert_frame(
        message: &str,
        name: &str,
        line: u32,
        col: u32,
        text: &str,
        previous: Option<&str>,
    ) {
        let width = line.to_string().len();
        let previous_frame = match previous {
            Some(prev) if line > 1 => format!("  {:>width$} | {prev}\n", line - 1),
            _ => String::new(),
        };
        let caret = format!("  {:width$} | {}^", "", " ".repeat(col as usize - 1));
        let expected =
            format!("at {name}:{line}:{col}\n\n{previous_frame}> {line} | {text}\n{caret}");
        assert!(
            message.ends_with(&expected),
            "expected ending:\n{expected}\nmessage:\n{message}"
        );
        assert!(
            !message.contains("__ps_"),
            "lowered identifier leaked:\n{message}"
        );
    }
    for (label, code, line, col, text, previous) in [
        (
            "entry",
            "import {a} from './m.js'\nconst y = a(1); let x; let x;\n",
            2u32,
            28u32,
            "const y = a(1); let x; let x;",
            Some("import {a} from './m.js'"),
        ),
        (
            "crlf",
            "import {a} from './m.js'\r\nconst y = a(1); let x; let x;\r\n",
            2,
            28,
            "const y = a(1); let x; let x;",
            Some("import {a} from './m.js'"),
        ),
        (
            "multi-line import",
            "import {\n  a,\n} from './m.js'\nconst y = a(1); let x; let x;\n",
            4,
            28,
            "const y = a(1); let x; let x;",
            Some("} from './m.js'"),
        ),
    ] {
        let bench = module_bench(
            Modules::new(MemoryLoader::new().with_source("m.js", dep)),
            dir.path(),
        );
        let diagnostic = bench.failed(code);
        assert_eq!(diagnostic.kind, DiagnosticKind::ParseError, "{label}");
        assert_eq!(diagnostic.location, Some((line, col)), "{label}");
        assert_frame(
            &diagnostic.message_lossy(),
            "<program>",
            line,
            col,
            text,
            previous,
        );
    }

    // UTF-16 columns after astral characters and accented letters.
    let unicode_line = "const tag = '🚀café'; const y = a(1); let x; let x;";
    let unicode_col = unicode_line[..unicode_line.rfind('x').unwrap()]
        .encode_utf16()
        .count() as u32
        + 1;
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("m.js", dep)),
        dir.path(),
    );
    let diagnostic = bench.failed(&format!("import {{a}} from './m.js'\n{unicode_line}\n"));
    assert_eq!(diagnostic.location, Some((2, unicode_col)));
    assert_frame(
        &diagnostic.message_lossy(),
        "<program>",
        2,
        unicode_col,
        unicode_line,
        Some("import {a} from './m.js'"),
    );

    // Erasable TypeScript annotations on the line before the duplicate declaration.
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_ts("m.ts", "export function a(v: number): number { return v }"),
        ),
        dir.path(),
    );
    let diagnostic = bench.failed_ts(
        "import {a} from './m.ts'\nconst v: number = 1; const y = a(1); let x; let x;\n",
    );
    let ts_line = "const v: number = 1; const y = a(1); let x; let x;";
    let ts_col = ts_line[..ts_line.rfind('x').unwrap()]
        .encode_utf16()
        .count() as u32
        + 1;
    assert_eq!(diagnostic.location, Some((2, ts_col)));
    assert_frame(
        &diagnostic.message_lossy(),
        "<program>",
        2,
        ts_col,
        ts_line,
        Some("import {a} from './m.ts'"),
    );

    // The same error inside an imported module, lowered on its own line after its own import.
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("n.js", dep).with_source(
            "entry.js",
            "import {a} from './n.js'\nconst y = a(1); let x; let x;\n",
        )),
        dir.path(),
    );
    let outcome = bench.modules.run_with(
        &limited(&bench),
        "import './entry.js'; return 1;",
        "main.js",
        false,
        &ProgramOptions::new(),
    );
    let diagnostic = err_json(outcome);
    assert_eq!(diagnostic.kind, DiagnosticKind::ParseError);
    assert_eq!(diagnostic.location, Some((2, 28)));
    assert_frame(
        &diagnostic.message_lossy(),
        "entry.js",
        2,
        28,
        "const y = a(1); let x; let x;",
        Some("import {a} from './n.js'"),
    );
}

/// The position map is kept with a lowered module's bytes: a throw inside a precompiled module that calls its imports
/// is reported at the column written.
#[test]
fn a_precompiled_module_reports_the_written_columns() {
    let dir = TempDir::new("lowered-positions-psbc");
    let loader = MemoryLoader::new().with_source("n.js", "export function a(v) { return v }");
    let pre = Modules::precompile(
        "import {a} from './n.js'\nexport function boom() { const v = a(1) + a(2); throw new Error('boom ' + v) }",
        "x.js",
        false,
    )
    .expect("precompiles");
    let module = CompiledModule::from_bytes(&pre.bytes).expect("the bytes decode");
    loader.insert_compiled("x.js", module, pre.has_tla);
    let bench = module_bench(Modules::new(loader), dir.path());
    let d = bench.failed("import {boom} from './x.js'\nlet n = 1\nconst y = n + boom()\n");
    let message = d.message_lossy();
    assert_eq!(d.location, Some((2, 55)), "{message}");
    assert!(message.contains("at boom (x.js:2:55)"), "{message}");
}

/// The position map is kept in a suspended run's state, for the entry and for the modules it loaded: an error after
/// the resume is reported at the column written.
#[test]
fn a_resumed_run_reports_the_written_columns() {
    let dir = TempDir::new("lowered-positions-resume");
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_source("n.js", "export function a(v) { return v }")
                .with_source(
                    "x.js",
                    "import {a} from './n.js'\nexport function boom() { const v = a(1) + a(2); throw new Error('boom ' + v) }",
                ),
        ),
        dir.path(),
    );
    let gate = Gate::default();
    let attempts = Arc::new(AtomicU32::new(0));
    let runtime = base_runtime(&bench)
        .globals({
            let gate = gate.clone();
            let attempts = attempts.clone();
            move |_| {
                let gate = gate.clone();
                let attempts = attempts.clone();
                let host_double = HostFunction::new_async(move |args, _| {
                    gate.mark();
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let value = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                    async move {
                        if attempt == 0 {
                            std::future::pending::<()>().await;
                        }
                        Ok(HostValue::Number(value * 2.0))
                    }
                })
                .idempotent();
                vec![("hostDouble".to_owned(), HostValue::from(host_double))]
            }
        })
        .limits(Limits {
            timeout_ms: Some(30_000),
            ..Limits::default()
        });
    let entry = bench
        .modules
        .prepare_entry(
            "import {a} from './n.js'\nimport {boom} from './x.js'\nconst v = await hostDouble(a(1))\nconst y = a(v) + boom()\n",
            "entry.js",
            false,
        )
        .expect("prepares");
    let compiled = entry.compile(&runtime).expect("compiles");
    let program = runtime.program(
        &compiled,
        &ProgramOptions::new().run_id("positions-suspend"),
    );
    let state = suspend_to_snapshot(program, &gate);
    let decoded =
        psychoscript::from_bytes(&psychoscript::to_bytes(&state)).expect("the state reads back");
    let outcome = runtime
        .resume(&decoded)
        .unwrap_or_else(|error| panic!("the state resumes: {error}"))
        .run_resumable()
        .expect("not interrupted");
    let d = match outcome {
        RunOutcome::Done(done) => err_json(done),
        RunOutcome::Suspended(_) => panic!("the resumed run suspended again"),
    };
    let message = d.message_lossy();
    assert_eq!(d.location, Some((2, 55)), "{message}");
    assert!(message.contains("at boom (x.js:2:55)"), "{message}");
    assert!(message.contains("at <program>:4:18"), "{message}");
}

/// A limit stop located at its site (`Limits::max_objects`) in a lowered entry is reported at the column written.
#[test]
fn a_located_limit_stop_reports_the_written_column() {
    let dir = TempDir::new("lowered-positions-limit");
    let bench = module_bench(
        Modules::new(MemoryLoader::new().with_source("m.js", "export function a(v) { return v }")),
        dir.path(),
    );
    let runtime = base_runtime(&bench).limits(Limits {
        timeout_ms: Some(30_000),
        max_objects: Some(10_000),
        ..Limits::default()
    });
    let outcome = bench.modules.run_with(
        &runtime,
        "import {a} from './m.js'\nconst keep = []\nwhile (true) keep.push(a(1), {})\n",
        "entry.js",
        false,
        &ProgramOptions::new(),
    );
    let d = err_json(outcome);
    // `{}` is at 3:30 as written; the rewritten `a` before it on the line is 11 characters longer.
    assert_eq!(d.location, Some((3, 30)), "{}", d.message_lossy());
}

/// UTF-8 multibyte text, astral emoji (2 UTF-16 code units), CRLF line endings, and erasable TypeScript
/// annotations all report the exact 1-based line and UTF-16 column as written across lowered imports.
#[test]
fn utf8_astral_emoji_crlf_and_ts_stripping_report_written_columns() {
    let dir = TempDir::new("lowered-positions-utf8-crlf-ts");
    let dep = "export function fn1(v: string): string { return v; }\r\n";
    let mid = concat!(
        "import { fn1 } from \"./dep.ts\";\r\n",
        "type Label = string;\r\n",
        "export function boom(tag: Label = \"🔥🚀\"): number {\r\n",
        "  const prefix: string = fn1(\"café 🚀\") + \"🚀\"; return null.x;\r\n",
        "}\r\n",
    );
    let entry = concat!(
        "import { boom } from \"./mid.ts\";\r\n",
        "type Flag = boolean;\r\n",
        "const ok: Flag = true; const s: string = \"café 🚀\"; const r: number = boom(s);\r\n",
        "return r;\r\n",
    );
    let bench = module_bench(
        Modules::new(
            MemoryLoader::new()
                .with_ts("dep.ts", dep)
                .with_ts("mid.ts", mid),
        ),
        dir.path(),
    );
    let d = bench.failed_ts(entry);
    let message = d.message_lossy();
    let mid_line4 = mid.lines().nth(3).unwrap();
    let expected_mid_col = mid_line4[..mid_line4.find("null").unwrap()]
        .encode_utf16()
        .count() as u32
        + 1;
    let entry_line3 = entry.lines().nth(2).unwrap();
    let expected_entry_col = entry_line3[..entry_line3.find("boom").unwrap()]
        .encode_utf16()
        .count() as u32
        + 1;
    assert_eq!(d.location, Some((4, expected_mid_col)), "{message}");
    assert!(
        message.contains(&format!("at boom (mid.ts:4:{expected_mid_col})")),
        "expected mid.ts:4:{expected_mid_col} in {message}"
    );
    assert!(
        message.contains(&format!("at <program>:3:{expected_entry_col}")),
        "expected <program>:3:{expected_entry_col} in {message}"
    );
}
