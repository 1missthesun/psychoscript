//! ES modules for PsychoScript: a loader-extensible module system with live bindings, top-level await and
//! dynamic import.
//!
//! A [`ModuleLoader`] turns a specifier into one of three things: source, which this module lowers and compiles;
//! a compiled module, ready to run; or a value the host already holds. Static imports are discovered and compiled
//! ahead of the run, in parallel, so an `import` is a lookup in a cache when the program reaches it. The
//! JavaScript half is the cached boot module `"std:modules"`, which installs `__ps_mod`; the embedder's half is
//! the host global `__ps_mod_host` this extension contributes, which resolves ids to compiled modules and values.
//!
//! An embedder picks a loader ([`MemoryLoader`] for a map of modules, [`FsLoader`] for a directory), makes the
//! module system from it, and adds it to the runtime as an extension.

mod graph;
mod loaders;
mod lower;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use psychoscript::{
    CompileOptions, Compiled, CompiledModule, Data, Diagnostic, DiagnosticKind, HostError,
    HostFunction, HostValue, Limits, Outcome, ProgramOptions, Run, Runtime, Val,
};

pub use loaders::{FsLoader, MemoryLoader};

use graph::{CachedCompiled, CompileConfig, ResolvedEdge, ResolvedGraph};

/// The kind of module an import asks for: plain JavaScript, or JSON parsed into a default export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ImportKind {
    Js,
    Json,
}

/// The import kind in effect on this thread, and what a load answered about it.
#[derive(Clone, Copy)]
struct KindState {
    kind: ImportKind,
    kind_aware: bool,
    cached_json: bool,
}

impl KindState {
    const fn new(kind: ImportKind) -> Self {
        Self {
            kind,
            kind_aware: false,
            cached_json: false,
        }
    }
}

// One load runs to completion on the thread that started it, and a wave gives each edge to exactly one thread, so
// a cell is the whole of what a loader needs to see the kind it is loading for.
std::thread_local! {
    static KIND_STATE: std::cell::Cell<KindState> = const { std::cell::Cell::new(KindState::new(ImportKind::Js)) };
}

/// The kind a load ran under, restored when the load ends, panic included.
struct KindGuard(KindState);

impl Drop for KindGuard {
    fn drop(&mut self) {
        KIND_STATE.with(|cell| cell.set(self.0));
    }
}

/// Makes `kind` the import kind of this thread's current load until the returned guard is dropped.
fn enter_kind(kind: ImportKind) -> KindGuard {
    KindGuard(KIND_STATE.with(|cell| cell.replace(KindState::new(kind))))
}

/// The kind of module this thread is loading for.
pub(crate) fn current_import_kind() -> ImportKind {
    KIND_STATE.with(|cell| cell.get().kind)
}

/// Records that the loader read the import kind, so its answer may differ by kind.
pub(crate) fn mark_kind_aware() {
    KIND_STATE.with(|cell| {
        let mut state = cell.get();
        state.kind_aware = true;
        cell.set(state);
    });
}

/// Records that the loader answered with a compilation it had cached for JSON.
pub(crate) fn mark_cached_json() {
    KIND_STATE.with(|cell| {
        let mut state = cell.get();
        state.cached_json = true;
        cell.set(state);
    });
}

/// Runs `f` with `kind` as this thread's import kind.
pub(crate) fn with_import_kind<R>(kind: ImportKind, f: impl FnOnce() -> R) -> R {
    let _guard = enter_kind(kind);
    f()
}

/// What one load answered: the loader's result, and what the thread's kind state saw of it.
pub(crate) struct LoadOutcome {
    pub loaded: Result<Option<LoadedModule>, String>,
    pub kind_aware: bool,
    pub cached_json: bool,
}

/// Loads one specifier under `kind`, reporting what the loader did with the kind.
pub(crate) fn load_with_kind(
    loader: &dyn ModuleLoader,
    referrer: Option<&str>,
    specifier: &str,
    kind: ImportKind,
) -> LoadOutcome {
    let _guard = enter_kind(kind);
    let loaded = loader.load(referrer, specifier);
    let state = KIND_STATE.with(std::cell::Cell::get);
    LoadOutcome {
        loaded,
        kind_aware: state.kind_aware,
        cached_json: state.cached_json,
    }
}

/// What a [`ModuleLoader`] found for one import specifier.
#[derive(Debug, Clone)]
pub enum LoadedModule {
    /// Source to lower and compile: the id is the module's canonical name.
    Source {
        id: String,
        code: String,
        /// Whether the source is erasable TypeScript.
        typescript: bool,
    },
    /// A module already compiled, by the id it is cached under.
    Compiled {
        id: String,
        module: CompiledModule,
        /// Whether the module has top-level await; its factory is then async.
        has_tla: bool,
    },
    /// A value the host holds, exposed to the program as a namespace over its properties.
    Value { id: String, value: HostValue },
}

/// Where modules come from: an embedder implements this over a filesystem, a map, a package store or anything
/// else. Loading happens while a program is prepared, so it may block; the graph compiles modules on several
/// threads and calls this from each of them.
pub trait ModuleLoader: Send + Sync {
    /// Loads one specifier, relative to the module the import is in (`None` for an entry program), or
    /// `Ok(None)` when nothing here answers it and the host's own modules should.
    fn load(&self, referrer: Option<&str>, specifier: &str)
    -> Result<Option<LoadedModule>, String>;

    /// A digest of what the loader may reach, folded into a snapshot's `hosts_id` when the runtime asks for one.
    fn scope_id(&self) -> Option<String> {
        None
    }

    /// Called once for each module this graph compiled, before the program runs. A loader that caches compiled
    /// modules can keep it; the default does nothing.
    fn on_compiled(&self, _id: &str, _module: &CompiledModule, _has_tla: bool) {}
}

/// Why a module could not be prepared.
#[derive(Debug, thiserror::Error)]
pub enum ModuleError {
    /// A loader failed to load a specifier.
    #[error("cannot load module \"{specifier}\": {message}")]
    Load {
        referrer: Option<String>,
        specifier: String,
        message: String,
    },
    /// A source module could not be parsed.
    #[error("cannot parse module \"{name}\": {}", .diagnostic.message_lossy())]
    Parse {
        name: String,
        diagnostic: Diagnostic,
    },
    /// A module could not be compiled.
    #[error("cannot compile module \"{name}\": {}", .diagnostic.message_lossy())]
    Compile {
        name: String,
        diagnostic: Diagnostic,
    },
    /// Precompiled bytes could not be decoded.
    #[error("cannot decode a precompiled module: {0}")]
    Decode(#[from] psychoscript::DecodeError),
    /// The module system itself failed: a bug or an impossible state.
    #[error("{0}")]
    Internal(String),
}

impl ModuleError {
    /// The error as a run's diagnostic: a parse or compile error keeps its own diagnostic, and the rest become
    /// execution failures.
    pub fn into_diagnostic(self) -> Diagnostic {
        match self {
            ModuleError::Parse { diagnostic, .. } | ModuleError::Compile { diagnostic, .. } => {
                diagnostic
            }
            ModuleError::Load {
                referrer,
                specifier,
                message,
            } => {
                let message = match referrer {
                    Some(referrer) => format!(
                        "Cannot load module \"{specifier}\" imported from \"{referrer}\": {message}"
                    ),
                    None => format!("Cannot load module \"{specifier}\": {message}"),
                };
                execution_failure(message)
            }
            ModuleError::Decode(error) => {
                execution_failure(format!("Cannot decode a precompiled module: {error}"))
            }
            ModuleError::Internal(message) => execution_failure(message),
        }
    }

    /// The diagnostic behind a parse or compile error, for a caller that wants its location and suggestions.
    pub fn diagnostic(&self) -> Option<&Diagnostic> {
        match self {
            ModuleError::Parse { diagnostic, .. } | ModuleError::Compile { diagnostic, .. } => {
                Some(diagnostic)
            }
            _ => None,
        }
    }
}

fn execution_failure(message: String) -> Diagnostic {
    Diagnostic {
        kind: DiagnosticKind::ExecutionFailure,
        message: message.into(),
        location: None,
        suggestions: Vec::new(),
    }
}

/// A module compiled ahead of time, with the source it came from.
#[derive(Debug, Clone)]
pub struct PrecompiledModule {
    /// The module's canonical name.
    pub id: String,
    /// The compiled module as `.psbc` bytes, for a cache.
    pub bytes: Vec<u8>,
    pub module: CompiledModule,
    /// Whether the module has top-level await.
    pub has_tla: bool,
    /// The specifiers of its static imports, for a loader that must find them ahead of time.
    pub static_imports: Vec<String>,
    pub typescript: bool,
}

/// An entry program whose imports are discovered, compiled and cached, ready to run any number of times.
#[derive(Debug, Clone)]
pub struct PreparedEntry {
    /// The entry's canonical name.
    pub name: String,
    /// The lowered entry: plain JavaScript that calls the module runtime for its imports.
    pub code: String,
    /// Wrapper lines prepended before the body, subtracted when reporting a position.
    pub(crate) line_offset: u32,
    /// The edits lowering made, so a position is reported at the column written.
    pub(crate) positions: psychoscript::PositionMap,
    /// The source as written, so a parse error's excerpt shows it rather than the lowered code.
    pub(crate) written_source: std::sync::Arc<str>,
    pub typescript: bool,
    /// Whether the entry has top-level await, directly or through an import.
    pub has_tla: bool,
    /// The specifiers of the entry's static imports.
    pub static_imports: Vec<String>,
    /// How many modules and values its graph loaded.
    pub loaded_count: usize,
}

impl PreparedEntry {
    /// The lowered entry program.
    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_typescript(&self) -> bool {
        self.typescript
    }

    pub fn has_tla(&self) -> bool {
        self.has_tla
    }

    /// Wrapper lines prepended before the entry's body, subtracted when reporting a position.
    pub fn line_offset(&self) -> u32 {
        self.line_offset
    }

    /// Compiles the lowered entry once, for `Runtime::execute_with` or a repeated run.
    pub fn compile(&self, runtime: &Runtime) -> Result<Compiled, Diagnostic> {
        runtime.compile_with(
            &self.code,
            &CompileOptions::new()
                .typescript(self.typescript)
                .line_offset(self.line_offset)
                .positions(self.positions.clone())
                .written_source(self.written_source.clone()),
        )
    }

    /// The options a run of this entry needs.
    pub fn program_options(&self) -> ProgramOptions {
        ProgramOptions::new().typescript(self.typescript)
    }
}

/// The module system of a runtime: a loader, the compiled modules found so far, and the host global the module
/// runtime resolves ids through.
///
/// Cloning it shares the cache, so an embedder prepares a program on one clone and runs it on the runtime that has
/// another.
#[derive(Clone)]
pub struct Modules {
    inner: Arc<ModulesInner>,
}

struct ModulesInner {
    loader: Arc<dyn ModuleLoader>,
    cache: RwLock<Cache>,
    /// Limits this module system's graphs compile under, when it was given its own; `None` takes them from the
    /// runtime an entry is prepared with, or from a default runtime.
    limits: Option<Limits>,
    /// The compile stack budget this module system's graphs compile under, when it was given its own.
    compile_stack_bytes: Option<usize>,
}

#[derive(Default)]
struct Cache {
    /// The compiled modules, by id and kind: the same source may be a JavaScript module and a JSON one.
    compiled: HashMap<(String, ImportKind), CachedCompiled>,
    /// The values a `Value` edge names, by id.
    values: HashMap<String, HostValue>,
    /// What each `(referrer, specifier, kind)` resolved to.
    edges: HashMap<(String, String, ImportKind), ResolvedEdge>,
}

impl ModulesInner {
    /// Takes a resolved graph in, replacing what was cached for the same ids and edges.
    ///
    /// The lock is taken only here, and never held across a loader call or an evaluation.
    fn merge(
        &self,
        resolved: ResolvedGraph,
        root_edge: Option<((String, String, ImportKind), ResolvedEdge)>,
        refresh_edges: bool,
    ) {
        let mut cache = self.cache.write().unwrap_or_else(PoisonError::into_inner);
        if refresh_edges {
            cache.edges.clear();
        }
        for (id, compiled) in resolved.compiled {
            cache.compiled.insert(id, compiled);
        }
        for (id, value) in resolved.values {
            cache.values.insert(id, value);
        }
        for (edge, resolved) in resolved.edges {
            cache.edges.insert(edge, resolved);
        }
        if let Some((key, edge)) = root_edge {
            cache.edges.insert(key, edge);
        }
    }
}

impl Modules {
    /// A module system over a loader.
    pub fn new(loader: impl ModuleLoader + 'static) -> Self {
        Self::from_arc(Arc::new(loader))
    }

    /// A module system over a loader the embedder already shares.
    pub fn from_arc(loader: Arc<dyn ModuleLoader>) -> Self {
        Self::with_inner(loader, None, None)
    }

    fn with_inner(
        loader: Arc<dyn ModuleLoader>,
        limits: Option<Limits>,
        compile_stack_bytes: Option<usize>,
    ) -> Self {
        Self {
            inner: Arc::new(ModulesInner {
                loader,
                cache: RwLock::new(Cache::default()),
                limits,
                compile_stack_bytes,
            }),
        }
    }

    /// Sets the limits this module system's modules are compiled under, including
    /// [`Limits::max_source_bytes`](psychoscript::Limits::max_source_bytes), which then bounds each module's raw
    /// source before it is parsed, as it bounds an entry.
    ///
    /// # Panics
    ///
    /// Under the same conditions as [`Runtime::limits`](psychoscript::Runtime::limits), which it validates
    /// against.
    pub fn with_limits(self, limits: Limits) -> Self {
        let _ = Runtime::make().limits(limits);
        self.configure(|inner| inner.limits = Some(limits))
    }

    /// Sets the native stack this module system's modules are compiled with, in bytes; see
    /// [`Runtime::compile_stack_bytes`](psychoscript::Runtime::compile_stack_bytes). A module nested deeper than
    /// it compiles on a helper thread with the stack it needs, rather than on the thread the host drives.
    pub fn with_compile_stack_bytes(self, bytes: usize) -> Self {
        self.configure(|inner| inner.compile_stack_bytes = Some(bytes))
    }

    /// Returns the module system with `change` applied to its configuration, reusing its allocation when it is
    /// the only owner.
    ///
    /// A clone keeps compiling its graphs the way it did: only this value's configuration changes, and it starts
    /// with an empty cache rather than sharing compiled modules made under another configuration.
    fn configure(self, change: impl FnOnce(&mut ModulesInner)) -> Self {
        match Arc::try_unwrap(self.inner) {
            Ok(mut inner) => {
                change(&mut inner);
                Self {
                    inner: Arc::new(inner),
                }
            }
            Err(shared) => {
                let mut inner = ModulesInner {
                    loader: shared.loader.clone(),
                    cache: RwLock::new(Cache::default()),
                    limits: shared.limits,
                    compile_stack_bytes: shared.compile_stack_bytes,
                };
                change(&mut inner);
                Self {
                    inner: Arc::new(inner),
                }
            }
        }
    }

    /// Lowers and compiles one module on its own, without resolving its imports. Its `has_tla` is what the
    /// source has itself.
    pub fn precompile(
        code: &str,
        name: &str,
        typescript: bool,
    ) -> Result<PrecompiledModule, ModuleError> {
        Self::precompile_with_tla(code, name, typescript, false)
    }

    /// As [`Modules::precompile`], with the module's top-level await forced on: a loader may know it from
    /// elsewhere, as for a module whose import of an async module was already lowered.
    pub fn precompile_with_tla(
        code: &str,
        name: &str,
        typescript: bool,
        force_tla: bool,
    ) -> Result<PrecompiledModule, ModuleError> {
        let config = CompileConfig::for_modules(None, None, None);
        config.check_source_limit(code, name)?;
        let analysis = lower::analyze_module(config.runtime(), code, name, typescript)?;
        let has_tla = analysis.local_has_tla || force_tla;
        let lowered = lower::lower_module(
            config.runtime(),
            code,
            name,
            typescript,
            lower::LowerKind::Module { has_tla },
            |_| has_tla,
        )?;
        let options = CompileOptions::new()
            .typescript(typescript)
            .line_offset(lowered.prologue_lines)
            .positions(lowered.positions.clone())
            .written_source(code);
        let module = config.compile_lowered(&lowered.code, code.len(), name, &options)?;
        Ok(PrecompiledModule {
            id: name.to_owned(),
            bytes: module.to_bytes(),
            module,
            has_tla,
            static_imports: lowered.static_imports,
            typescript,
        })
    }

    /// Discovers, compiles and caches everything an entry imports, and lowers the entry itself, under this module
    /// system's own limits and compile stack budget; see [`Modules::prepare_entry_with`] to take them from a
    /// runtime.
    pub fn prepare_entry(
        &self,
        code: &str,
        name: &str,
        typescript: bool,
    ) -> Result<PreparedEntry, ModuleError> {
        self.prepare_entry_inner(None, code, name, typescript)
    }

    /// As [`Modules::prepare_entry`], compiling every module with `runtime`, so its
    /// [`Limits::max_source_bytes`](psychoscript::Limits::max_source_bytes) and
    /// [`Runtime::compile_stack_bytes`](psychoscript::Runtime::compile_stack_bytes) bound each module's
    /// source and compile stack as they bound the entry's.
    ///
    /// A limit or compile stack budget set on this module system
    /// ([`Modules::with_limits`], [`Modules::with_compile_stack_bytes`]) takes precedence over
    /// `runtime`'s: it is the module system's own configuration.
    pub fn prepare_entry_with(
        &self,
        runtime: &Runtime,
        code: &str,
        name: &str,
        typescript: bool,
    ) -> Result<PreparedEntry, ModuleError> {
        self.prepare_entry_inner(Some(runtime), code, name, typescript)
    }

    fn prepare_entry_inner(
        &self,
        runtime: Option<&Runtime>,
        code: &str,
        name: &str,
        typescript: bool,
    ) -> Result<PreparedEntry, ModuleError> {
        let config =
            CompileConfig::for_modules(self.inner.limits, self.inner.compile_stack_bytes, runtime);
        let mut resolved = graph::prepare_entry_graph(
            self.inner.loader.as_ref(),
            &config,
            code,
            name,
            typescript,
        )?;
        let entry = resolved.entry_lowered.take().ok_or_else(|| {
            ModuleError::Internal(format!(
                "the module graph of \"{name}\" has no lowered entry"
            ))
        })?;
        let has_tla = resolved.root_has_tla;
        let loaded_count = resolved.loaded_count;
        self.inner.merge(resolved, None, true);
        Ok(PreparedEntry {
            name: name.to_owned(),
            code: entry.code,
            line_offset: entry.prologue_lines,
            positions: entry.positions,
            written_source: std::sync::Arc::<str>::from(code),
            typescript,
            has_tla,
            static_imports: entry.static_imports,
            loaded_count,
        })
    }

    /// Prepares a synchronous module for `Session::eval_compiled`: its imports are cached, and what it returns is
    /// its exports.
    ///
    /// A module with top-level await cannot be executed by a synchronous evaluation, so it is refused here.
    pub fn prepare_module(
        &self,
        code: &str,
        name: &str,
        typescript: bool,
    ) -> Result<CompiledModule, ModuleError> {
        let entry = self.prepare_entry(code, name, typescript)?;
        if entry.has_tla {
            return Err(ModuleError::Internal(format!(
                "module \"{name}\" uses top-level await and cannot be prepared for a synchronous evaluation"
            )));
        }
        let config =
            CompileConfig::for_modules(self.inner.limits, self.inner.compile_stack_bytes, None);
        let options = CompileOptions::new()
            .typescript(typescript)
            .line_offset(entry.line_offset)
            .positions(entry.positions.clone())
            .written_source(entry.written_source.clone());
        config.compile_lowered(&entry.code, code.len(), name, &options)
    }

    /// Prepares and compiles an entry program.
    pub fn compile_entry(
        &self,
        runtime: &Runtime,
        code: &str,
        name: &str,
        typescript: bool,
    ) -> Result<Compiled, Diagnostic> {
        self.prepare_entry_with(runtime, code, name, typescript)
            .map_err(ModuleError::into_diagnostic)?
            .compile(runtime)
    }

    /// Prepares, compiles and runs an entry program.
    pub fn run(&self, runtime: &Runtime, code: &str, name: &str, typescript: bool) -> Outcome {
        self.run_with(runtime, code, name, typescript, &ProgramOptions::new())
    }

    /// As [`Modules::run`], with the run's own program options; `typescript` is applied to them.
    pub fn run_with(
        &self,
        runtime: &Runtime,
        code: &str,
        name: &str,
        typescript: bool,
        options: &ProgramOptions,
    ) -> Outcome {
        let entry = match self.prepare_entry_with(runtime, code, name, typescript) {
            Ok(entry) => entry,
            Err(error) => return failed(error.into_diagnostic()),
        };
        match entry.compile(runtime) {
            Ok(compiled) => {
                runtime.execute_with(&compiled, &options.clone().typescript(typescript))
            }
            Err(diagnostic) => failed(diagnostic),
        }
    }

    /// Forgets every module and edge found so far; the loader is kept.
    pub fn clear_cache(&self) {
        let mut cache = self
            .inner
            .cache
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        cache.compiled.clear();
        cache.values.clear();
        cache.edges.clear();
    }
}

fn failed(diagnostic: Diagnostic) -> Outcome {
    Outcome {
        result: Err(diagnostic),
        warnings: Vec::new(),
        logs: Vec::new(),
        truncated: false,
        metadata: Data::Null,
    }
}

impl psychoscript::Extension for Modules {
    /// `__ps_mod_host`: what the boot module's `__ps_mod` asks for a specifier, a module's factory and a host
    /// value. Each call takes the cache lock only for a lookup or an insert, and evaluates modules outside it.
    fn globals(&self, _run: &Run) -> Vec<(String, HostValue)> {
        let lookup = {
            let inner = self.inner.clone();
            HostFunction::direct(move |ctx, args| {
                let referrer = ctx
                    .text(args.get(0))
                    .map(|text| text.into_owned())
                    .unwrap_or_default();
                let specifier = ctx
                    .text(args.get(1))
                    .map(|text| text.into_owned())
                    .unwrap_or_default();
                let kind = match ctx.text(args.get(2)).as_deref() {
                    Some("json") => ImportKind::Json,
                    _ => ImportKind::Js,
                };
                let edge = match resolve_edge(&inner, &referrer, &specifier, kind) {
                    Ok(edge) => edge,
                    Err(ResolveError::Syntax(message)) => {
                        let object = ctx.object();
                        ctx.set(object, "k", Val::num(3.0))?;
                        let error = ctx.string(&message);
                        ctx.set(object, "err", error)?;
                        return Ok(object);
                    }
                    Err(ResolveError::Error(message)) => return Err(ctx.error(&message)),
                };
                let object = ctx.object();
                match edge {
                    ResolvedEdge::Fallthrough => {
                        ctx.set(object, "k", Val::num(0.0))?;
                    }
                    ResolvedEdge::Compiled { id, has_tla } => {
                        ctx.set(object, "k", Val::num(1.0))?;
                        let id = ctx.string(&id);
                        ctx.set(object, "id", id)?;
                        ctx.set(object, "tla", Val::bool(has_tla))?;
                    }
                    ResolvedEdge::Value { id } => {
                        ctx.set(object, "k", Val::num(2.0))?;
                        let id = ctx.string(&id);
                        ctx.set(object, "id", id)?;
                    }
                }
                Ok(object)
            })
        };

        let eval = {
            let inner = self.inner.clone();
            HostFunction::direct(move |ctx, args| {
                let id = ctx
                    .text(args.get(0))
                    .map(|text| text.into_owned())
                    .unwrap_or_default();
                let kind = match ctx.text(args.get(1)).as_deref() {
                    Some("json") => ImportKind::Json,
                    _ => ImportKind::Js,
                };
                // Clone the module and drop the lock before evaluating: a module's evaluation may import another
                // and come back through this same function.
                let module = {
                    let cache = inner.cache.read().unwrap_or_else(PoisonError::into_inner);
                    cache
                        .compiled
                        .get(&(id.clone(), kind))
                        .map(|compiled| compiled.module.clone())
                };
                let Some(module) = module else {
                    let message = format!("Unknown module \"{id}\".");
                    return Err(ctx.error(&message));
                };
                ctx.eval_compiled(&module)
            })
        };

        let value = {
            let inner = self.inner.clone();
            HostFunction::new(move |args, _call| {
                let id = args
                    .first()
                    .and_then(|value| value.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let value = {
                    let cache = inner.cache.read().unwrap_or_else(PoisonError::into_inner);
                    cache.values.get(&id).cloned()
                };
                match value {
                    Some(value) => Ok(value),
                    None => Err(HostError::located(
                        "Error",
                        format!("Unknown module \"{id}\"."),
                    )),
                }
            })
        };

        vec![(
            "__ps_mod_host".to_owned(),
            HostValue::object([
                ("lookup", HostValue::from(lookup)),
                ("eval", HostValue::from(eval)),
                ("value", HostValue::from(value)),
            ]),
        )]
    }

    /// The module runtime, compiled once for the process.
    fn boot_modules(&self) -> Vec<CompiledModule> {
        runtime_boot_module().into_iter().collect()
    }

    fn scope_id(&self) -> Option<String> {
        self.inner.loader.scope_id()
    }
}

/// Why a specifier could not be resolved: a failure the run reports, or source its runtime reports as a
/// syntax error.
enum ResolveError {
    Error(String),
    Syntax(String),
}

/// What a module error becomes for a module runtime lookup: a parse error keeps its message as a `SyntaxError`,
/// and everything else is a load or compile failure.
fn resolve_module_error(error: ModuleError) -> ResolveError {
    if let ModuleError::Parse { ref diagnostic, .. } = error {
        let message = diagnostic.message_lossy();
        if let Some(rest) = message.strip_prefix("SyntaxError: ") {
            return ResolveError::Syntax(rest.to_owned());
        }
    }
    ResolveError::Error(error.to_string())
}

/// The cached compilations one kind of import of `id` is stored under.
fn cache_compiled(
    inner: &ModulesInner,
    id: &str,
    kind: ImportKind,
    module: CompiledModule,
    has_tla: bool,
) {
    let mut cache = inner.cache.write().unwrap_or_else(PoisonError::into_inner);
    cache
        .compiled
        .insert((id.to_owned(), kind), CachedCompiled { module, has_tla });
}

/// Resolves one edge the cache doesn't have, loading it and, for source, its whole graph.
///
/// No lock is held while the loader or the graph runs.
fn resolve_edge(
    inner: &ModulesInner,
    referrer: &str,
    specifier: &str,
    kind: ImportKind,
) -> Result<ResolvedEdge, ResolveError> {
    let key = (referrer.to_owned(), specifier.to_owned(), kind);
    {
        let cache = inner.cache.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(edge) = cache.edges.get(&key) {
            return Ok(edge.clone());
        }
    }

    let referrer = if referrer.is_empty() {
        None
    } else {
        Some(referrer)
    };
    let LoadOutcome {
        loaded,
        kind_aware,
        cached_json,
    } = load_with_kind(inner.loader.as_ref(), referrer, specifier, kind);
    let edge = match (kind, loaded) {
        (_, Err(message)) => return Err(ResolveError::Error(message)),
        (ImportKind::Json, Ok(None)) => {
            return Err(ResolveError::Error(format!(
                "Cannot import host module \"{specifier}\" as JSON."
            )));
        }
        (ImportKind::Json, Ok(Some(LoadedModule::Value { id, .. }))) => {
            return Err(ResolveError::Error(format!(
                "Cannot import host value module \"{id}\" as JSON."
            )));
        }
        (ImportKind::Json, Ok(Some(LoadedModule::Compiled { id, module, .. }))) => {
            if !cached_json {
                return Err(ResolveError::Error(format!(
                    "Cannot import precompiled module \"{id}\" as JSON."
                )));
            }
            cache_compiled(inner, &id, ImportKind::Json, module, false);
            ResolvedEdge::Compiled { id, has_tla: false }
        }
        (ImportKind::Json, Ok(Some(LoadedModule::Source { id, code, .. }))) => {
            let config = CompileConfig::for_modules(inner.limits, inner.compile_stack_bytes, None);
            let module = graph::validate_and_compile_json(&config, &id, &code)
                .map_err(resolve_module_error)?;
            if kind_aware {
                with_import_kind(ImportKind::Json, || {
                    inner.loader.on_compiled(&id, &module, false)
                });
            }
            cache_compiled(inner, &id, ImportKind::Json, module, false);
            ResolvedEdge::Compiled { id, has_tla: false }
        }
        (ImportKind::Js, Ok(None)) => ResolvedEdge::Fallthrough,
        (ImportKind::Js, Ok(Some(LoadedModule::Value { id, value }))) => {
            let mut cache = inner.cache.write().unwrap_or_else(PoisonError::into_inner);
            cache.values.insert(id.clone(), value);
            ResolvedEdge::Value { id }
        }
        (
            ImportKind::Js,
            Ok(Some(LoadedModule::Compiled {
                id,
                module,
                has_tla,
            })),
        ) => {
            cache_compiled(inner, &id, ImportKind::Js, module, has_tla);
            ResolvedEdge::Compiled { id, has_tla }
        }
        (
            ImportKind::Js,
            Ok(Some(LoadedModule::Source {
                id,
                code,
                typescript,
            })),
        ) => {
            let config = CompileConfig::for_modules(inner.limits, inner.compile_stack_bytes, None);
            let resolved = graph::prepare_dynamic_root(
                inner.loader.as_ref(),
                &config,
                id.clone(),
                code,
                typescript,
            )
            .map_err(resolve_module_error)?;
            let root_has_tla = resolved.root_has_tla;
            let root_id = resolved.root_id.clone().unwrap_or(id);
            inner.merge(resolved, None, false);
            ResolvedEdge::Compiled {
                id: root_id,
                has_tla: root_has_tla,
            }
        }
    };
    {
        let mut cache = inner.cache.write().unwrap_or_else(PoisonError::into_inner);
        cache.edges.insert(key, edge.clone());
    }
    Ok(edge)
}

/// The JavaScript half, compiled once per process. A failure would be a bug in this crate, and leaves the module
/// runtime uninstalled rather than panicking.
const RUNTIME_SOURCE: &str = include_str!("runtime.js");

static RUNTIME_MODULE: OnceLock<Option<CompiledModule>> = OnceLock::new();

fn runtime_boot_module() -> Option<CompiledModule> {
    RUNTIME_MODULE
        .get_or_init(|| {
            Runtime::make()
                .compile_module(RUNTIME_SOURCE, "std:modules")
                .ok()
        })
        .clone()
}
