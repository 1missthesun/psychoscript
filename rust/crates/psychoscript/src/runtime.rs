//! The runtime a host makes, the counterpart of the reference's `Runtime.make`: the host globals every run gets, its
//! modules, limits and translation, and the outcome of a run.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::data::Kept;
use crate::host::RunId;
use crate::{
    Code, Compiled, CompiledModule, Data, Diagnostic, HostString, HostValue, Interrupted, Json,
    Limits, Program, Snapshot, SnapshotError, from_bytes,
};

/// How a run ended: its value or failure, with what it logged and its metadata.
#[derive(Debug)]
pub struct Outcome {
    /// `Ok(value)`: the program's value as JSON data, `undefined` as `null`. Its strings keep unpaired surrogates;
    /// [`Outcome::json`] gives it as a `serde_json::Value`.
    pub result: Result<Data, Diagnostic>,
    /// Non-fatal diagnostics.
    pub warnings: Vec<Diagnostic>,
    /// What the program logged, a line each, with unpaired surrogates kept; [`Outcome::log_lines`] gives `String`s.
    pub logs: Vec<HostString>,
    /// Whether `max_output_bytes` cut the retained result or logs.
    pub truncated: bool,
    /// The run's metadata as its host functions left it (see [`Run::set_metadata`]); `null` when none was set.
    pub metadata: Data,
}

// The metadata is the host's, and may nest at any depth: copied without recursing.
impl Clone for Outcome {
    fn clone(&self) -> Self {
        Outcome {
            result: self.result.clone(),
            warnings: self.warnings.clone(),
            logs: self.logs.clone(),
            truncated: self.truncated,
            metadata: self.metadata.copy(),
        }
    }
}

impl Outcome {
    /// The result with its value as a `serde_json::Value`, U+FFFD for each unpaired surrogate.
    pub fn json(&self) -> Result<Json, Diagnostic> {
        self.result
            .as_ref()
            .map(Data::to_json)
            .map_err(Clone::clone)
    }

    /// The logs as `String`s, U+FFFD for each unpaired surrogate.
    pub fn log_lines(&self) -> Vec<String> {
        self.logs
            .iter()
            .map(|l| l.to_string_lossy().into_owned())
            .collect()
    }
}

const UNMEASURED: u64 = u64::MAX;

/// The run a runtime's globals are made for, the reference's `Run`: its id, and metadata its host functions may keep
/// across a suspend. A clone is the same run.
#[derive(Clone)]
pub struct Run {
    pub(crate) id: RunId,
    metadata: Arc<Mutex<Kept>>,
    heap_bytes: Arc<AtomicU64>,
    #[cfg(feature = "gc-stats")]
    stats: Arc<Mutex<crate::HeapStats>>,
}

impl Run {
    pub(crate) fn new(id: Option<String>, metadata: Data) -> Self {
        Self {
            id: Arc::new(id.map(std::sync::OnceLock::from).unwrap_or_default()),
            metadata: Arc::new(Mutex::new(Kept(metadata))),
            heap_bytes: Arc::new(AtomicU64::new(UNMEASURED)),
            #[cfg(feature = "gc-stats")]
            stats: Arc::default(),
        }
    }

    /// The last measured reachable bytes of the run's heap, in the size model of
    /// [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes): updated whenever the heap meter measures (under the
    /// limit at allocation milestones, as the body returns, and when the run ends; with
    /// [`Runtime::measure_heap`](crate::Runtime::measure_heap) at waits for the host). `None` before the first
    /// measurement, or when the run has neither.
    pub fn heap_bytes(&self) -> Option<u64> {
        match self.heap_bytes.load(Ordering::Relaxed) {
            UNMEASURED => None,
            bytes => Some(bytes),
        }
    }

    pub(crate) fn set_heap_bytes(&self, bytes: u64) {
        self.heap_bytes
            .store(bytes.min(UNMEASURED - 1), Ordering::Relaxed);
    }

    /// The run's heap as of its last stop for the host (`gc-stats` builds only).
    #[cfg(feature = "gc-stats")]
    #[doc(hidden)]
    pub fn heap_stats(&self) -> crate::HeapStats {
        self.stats().clone()
    }

    #[cfg(feature = "gc-stats")]
    pub(crate) fn stats(&self) -> std::sync::MutexGuard<'_, crate::HeapStats> {
        self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The run's id, the first part of its calls' keys: the one [`ProgramOptions::run_id`] gave, or a random UUID.
    pub fn id(&self) -> &str {
        self.id.get_or_init(crate::host::random_run_id)
    }

    /// The run's metadata: JSON data its host functions keep, which a saved run keeps in its state and the outcome
    /// reports. `null` until set.
    pub fn metadata(&self) -> Data {
        self.lock().copy()
    }

    pub fn set_metadata(&self, metadata: impl Into<Data>) {
        *self.lock() = Kept(metadata.into());
    }

    /// Changes the metadata in place.
    pub fn update_metadata<T>(&self, f: impl FnOnce(&mut Data) -> T) -> T {
        f(&mut self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.metadata.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("id", &self.id.get())
            .field("metadata", &**self.lock())
            .finish()
    }
}

/// How a host call's arguments carry program values the host can't hold, the reference's `Translate`. Every host
/// function in the runtime gets its arguments this way; the run's result only takes [`TranslateFunctions::Mark`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Translate {
    pub functions: TranslateFunctions,
    pub promises: TranslatePromises,
}

/// A program function inside an argument.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TranslateFunctions {
    /// Fails the call.
    #[default]
    Error,
    /// Leaves it out, as `JSON.stringify` does: an object's key is left out, an array's item is `null`, and an
    /// argument is `undefined`.
    Drop,
    /// Puts [`HostValue::FunctionMarker`](crate::HostValue::FunctionMarker) in its place, and
    /// [`Data::FunctionMarker`] in the run's result where a function would vanish too.
    Mark,
    /// Puts the text `fn.toString()` gives in its place, as a string. A host namespace's function is left out, and
    /// the run's result leaves functions out.
    Source,
}

/// A program promise inside an argument.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TranslatePromises {
    /// Fails the call.
    #[default]
    Error,
    /// Makes the call wait for it to settle and use its value. A rejection fails the call with its reason.
    Await,
}

/// Options for one program: [`Runtime::program`], [`Runtime::execute_with`], the reference's `ProgramOptions`.
#[derive(Clone, Debug, Default)]
pub struct ProgramOptions {
    pub(crate) bindings: Vec<(HostString, Data)>,
    pub(crate) run_id: Option<String>,
}

impl ProgramOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read-only JSON values bound in the program's outer scope, shadowable by top-level declarations. A host
    /// global of the same name wins.
    /// They take a `serde_json::Map`, or names and [`Data`] when a string must keep an unpaired surrogate.
    pub fn bindings<K: Into<HostString>, V: Into<Data>>(
        mut self,
        bindings: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        self.bindings = bindings
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }

    /// Names this run's host calls (`<run_id>:<callId>`); a random UUID by default.
    pub fn run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }
}

type GlobalsFn = dyn Fn(&Run) -> Vec<(String, HostValue)> + Send + Sync;

/// What a runtime shares with every run it starts.
#[derive(Clone)]
pub(crate) struct Setup {
    pub globals: Option<Arc<GlobalsFn>>,
    pub modules: Arc<[(String, String)]>,
    pub limits: Limits,
    pub translate: Translate,
    pub program_lines: Option<(u32, u32)>,
    pub locale: Option<Arc<dyn crate::locale::LocaleProvider>>,
    pub clock: Option<Arc<dyn crate::providers::ClockProvider>>,
    pub random: Option<Arc<dyn crate::providers::RandomProvider>>,
    pub measure_heap: bool,
    pub offload: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            globals: None,
            modules: Arc::from([]),
            limits: Limits::default(),
            translate: Translate::default(),
            program_lines: None,
            locale: None,
            clock: None,
            random: None,
            measure_heap: false,
            offload: true,
        }
    }
}

impl Setup {
    /// The host globals for a run, made when it starts or resumes.
    pub(crate) fn globals_for(&self, run: &Run) -> crate::host::Globals {
        match &self.globals {
            Some(globals) => globals(run).into(),
            None => std::sync::Arc::from([]),
        }
    }
}

/// A reusable confined runtime over host globals: each run of a program is independent. Cheap to clone, and shared
/// across threads.
#[derive(Clone, Default)]
pub struct Runtime {
    setup: Arc<Setup>,
}

impl Runtime {
    /// A runtime with no host globals, no limits, and the default translation; the reference's `Runtime.make()`.
    pub fn make() -> Self {
        Self::default()
    }

    /// The globals a program reaches, made for each run when it starts and again when it resumes, so they can keep
    /// the run's own state in its metadata: [`HostFunction`](crate::HostFunction)s,
    /// [`DurableFunction`](crate::DurableFunction)s, [`Namespace`](crate::Namespace)s, and plain values of them. A
    /// host global wins over a built-in of the same name.
    pub fn globals<F, I, K, V>(mut self, globals: F) -> Self
    where
        F: Fn(&Run) -> I + Send + Sync + 'static,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<HostValue>,
    {
        Arc::make_mut(&mut self.setup).globals = Some(Arc::new(move |run| {
            globals(run)
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect()
        }));
        self
    }

    /// Module names that load a global, beyond its own name: `("bun", "Bun")` makes `import "bun"` load `Bun`.
    pub fn modules<K: Into<String>, V: Into<String>>(
        mut self,
        modules: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Arc::make_mut(&mut self.setup).modules = modules
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect::<Vec<_>>()
            .into();
        self
    }

    /// Budgets enforced on each run. Time counts active time only, across every resume of a run.
    ///
    /// # Panics
    ///
    /// When `timeout_ms`, `max_heap_bytes` or `max_source_bytes` is `Some(0)`, or `max_value_depth` is `Some(0)` or
    /// more than [`MAX_VALUE_DEPTH_LIMIT`](crate::MAX_VALUE_DEPTH_LIMIT), which the reference refuses with a
    /// `RangeError`.
    pub fn limits(mut self, limits: Limits) -> Self {
        assert!(
            limits.timeout_ms != Some(0),
            "timeoutMs must be a safe integer greater than or equal to 1."
        );
        assert!(
            limits.max_heap_bytes != Some(0),
            "maxHeapBytes must be a safe integer greater than or equal to 1."
        );
        assert!(
            limits
                .max_value_depth
                .is_none_or(|d| (1..=crate::MAX_VALUE_DEPTH_LIMIT).contains(&d)),
            "maxValueDepth must be an integer from 1 to {}.",
            crate::MAX_VALUE_DEPTH_LIMIT
        );
        assert!(
            limits.max_source_bytes != Some(0),
            "max_source_bytes must be at least 1."
        );
        Arc::make_mut(&mut self.setup).limits = limits;
        self
    }

    /// How host calls' arguments carry functions and promises; see [`Translate`].
    pub fn translate(mut self, translate: Translate) -> Self {
        Arc::make_mut(&mut self.setup).translate = translate;
        self
    }

    /// The lines of the source that are the program's own, `first` to `last` (1-based, inclusive); the rest is the
    /// host's code around it (a prelude, an entry call). An error raised in the host's code, or by a host function
    /// called from it, is located at the nearest frame of the program on the stack (for an asynchronous host function,
    /// as the call was made), when there is one; so is [`Call::location`](crate::Call::location). Without it every
    /// line is the program's.
    pub fn program_lines(mut self, first: u32, last: u32) -> Self {
        Arc::make_mut(&mut self.setup).program_lines = Some((first, last));
        self
    }

    /// Whether a run driven as a future ([`Runtime::execute_async`], [`Program::run_async`],
    /// [`Program::run_resumable_async`]) moves stretches of compute past 1 ms to a worker thread (`true` by default;
    /// on wasm32, which yields to its executor instead, either way). Set to `false` to keep the run on the thread that
    /// polls it, so its CPU time counts on that thread and no worker thread is started.
    /// With `false`, a stretch of compute holds the polling thread until the next host wait or [`Limits::slice_ms`].
    pub fn offload(mut self, offload: bool) -> Self {
        Arc::make_mut(&mut self.setup).offload = offload;
        self
    }

    /// Measures each run's reachable heap at its waits for the host, once it has allocated a sixteenth of what it last
    /// reached, so [`Run::heap_bytes`] stays current for an idle run without
    /// [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes). Off by default; a limit's own measurements are the
    /// same either way.
    pub fn measure_heap(mut self, on: bool) -> Self {
        Arc::make_mut(&mut self.setup).measure_heap = on;
        self
    }

    /// What formats dates and numbers and compares strings for the locale-sensitive built-ins, instead of the default
    /// ([`IcuLocale`](crate::locale::IcuLocale) with the `locale` feature, else
    /// [`FallbackLocale`](crate::locale::FallbackLocale)); see [`LocaleProvider`](crate::locale::LocaleProvider).
    pub fn locale(mut self, provider: impl crate::locale::LocaleProvider + 'static) -> Self {
        Arc::make_mut(&mut self.setup).locale = Some(Arc::new(provider));
        self
    }

    /// What supplies the current wall-clock time and local time zone for `Date` (and `console.time`), instead of
    /// the host OS clock; see [`ClockProvider`](crate::providers::ClockProvider). With the default ICU locale
    /// provider, `Date.prototype.toLocale*String` also uses the clock's offset when no `timeZone` option is given
    /// (a custom [`Runtime::locale`] provider controls `toLocale*String` itself). Not saved in snapshots: a resumed
    /// run uses the resuming runtime's clock.
    pub fn clock(mut self, provider: impl crate::providers::ClockProvider + 'static) -> Self {
        Arc::make_mut(&mut self.setup).clock = Some(Arc::new(provider));
        self
    }

    /// What supplies randomness for `Math.random`, `crypto.randomUUID` and `crypto.getRandomValues`, instead of
    /// the default generator; see [`RandomProvider`](crate::providers::RandomProvider). Shared across runs started
    /// from this runtime (and its clones), and not saved in snapshots: a resumed run uses the resuming runtime's
    /// provider.
    pub fn random(mut self, provider: impl crate::providers::RandomProvider + 'static) -> Self {
        Arc::make_mut(&mut self.setup).random = Some(Arc::new(provider));
        self
    }

    /// Parses, compiles and runs `code` on the calling thread, blocking on asynchronous host work. An interrupted
    /// run ends with an `ExecutionFailure` saying so; [`Program::run`] tells the two apart.
    pub fn execute<'c>(&self, code: impl Into<Code<'c>>) -> Outcome {
        crate::run::execute(self, code.into(), &ProgramOptions::default())
    }

    /// [`Runtime::execute`] with [`ProgramOptions`]: bindings, a run id.
    pub fn execute_with<'c>(&self, code: impl Into<Code<'c>>, options: &ProgramOptions) -> Outcome {
        crate::run::execute(self, code.into(), options)
    }

    /// Runs `code` as a future on any executor. Dropping it interrupts the run and every host call in flight; a host
    /// call can interrupt it too, and then it ends with [`Interrupted`].
    pub async fn execute_async<'c>(
        &self,
        code: impl Into<Code<'c>>,
        options: &ProgramOptions,
    ) -> Result<Outcome, Interrupted> {
        self.program(code, options).run_async().await
    }

    /// A program, from its source or [compiled](Runtime::compile), ready to run once; nothing runs until
    /// [`Program::run`] or [`Program::run_async`]. Holds a clone of this runtime, so it is `'static`.
    pub fn program<'c>(&self, code: impl Into<Code<'c>>, options: &ProgramOptions) -> Program {
        Program::new(self, code.into(), options)
    }

    /// Runs `code`'s top level, as a run of it would, and keeps the run as a [`Session`](crate::Session) to call the
    /// functions in what the top level returns (an object of them), which stays in the run instead of crossing back:
    /// the session, and how its top level ended (its logs; `null` for its value). A session whose top level failed
    /// fails every call the same way.
    pub fn session<'c>(
        &self,
        code: impl Into<Code<'c>>,
        options: &ProgramOptions,
    ) -> (crate::Session, Outcome) {
        crate::Session::start(self, code.into(), options)
    }

    /// Runs `code`'s top level synchronously on the calling thread and keeps the VM alive as a
    /// single-thread, non-snapshotable [`LiveSession`](crate::LiveSession). Returns `Err` if
    /// compilation or top-level execution fails.
    pub fn live_session<'c>(
        &self,
        code: impl Into<Code<'c>>,
        options: &ProgramOptions,
    ) -> Result<crate::LiveSession, Diagnostic> {
        crate::LiveSession::start(self, code.into(), options)
    }

    /// A session continuing from the state [`Session::save`](crate::Session::save) gave, here or in another process
    /// built from the same version; checked as [`Runtime::resume`] checks a suspended run's.
    pub fn restore_session(&self, state: &Snapshot) -> Result<crate::Session, SnapshotError> {
        crate::Session::restore(self, state)
    }

    /// Parses and compiles a program once, for [`Runtime::program`] and the `execute` methods to run many times
    /// without doing it again; or the diagnostic a run of it would fail with first (an empty program, a syntax
    /// error). Unsupported syntax still fails where it runs, as from source. A compiled program runs in any runtime.
    pub fn compile(&self, code: &str) -> Result<Compiled, Diagnostic> {
        crate::run::compile_program(code, self.setup.limits.source_limit())
    }

    /// Parses and compiles a synchronous named module once into an immutable, `Send + Sync`
    /// [`CompiledModule`] ready to be executed in any [`Session`](crate::Session) via
    /// [`Session::eval_compiled`](crate::Session::eval_compiled) or
    /// [`HostCtx::eval_compiled`](crate::HostCtx::eval_compiled). Respects
    /// [`Limits::max_source_bytes`](crate::Limits::max_source_bytes).
    pub fn compile_module(&self, source: &str, name: &str) -> Result<CompiledModule, Diagnostic> {
        crate::run::compile_module(source, name, self.setup.limits.source_limit())
    }

    /// A program continuing a suspended run, from its state. It keeps the limits it was saved with, and its globals
    /// are made again for the run with its saved id and metadata. Fails with a [`SnapshotError`] when the state was
    /// saved by another build, with other host globals, from a source that no longer compiles the same, or is
    /// malformed or changed since it was saved.
    pub fn resume(&self, state: &Snapshot) -> Result<Program, SnapshotError> {
        Program::resume(self, state)
    }

    /// [`Runtime::resume`] from [`to_bytes`](crate::to_bytes).
    pub fn resume_bytes(&self, bytes: &[u8]) -> Result<Program, SnapshotError> {
        let state = from_bytes(bytes)?;
        Program::resume(self, &state)
    }

    pub(crate) fn setup(&self) -> &Setup {
        &self.setup
    }
}

// A runtime is shared across threads and cheap to clone.
const _: () = {
    const fn shared<T: Clone + Send + Sync + 'static>() {}
    shared::<Runtime>()
};
