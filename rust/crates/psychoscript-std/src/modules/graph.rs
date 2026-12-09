//! Static discovery of a module graph: every module a program imports, whether it has top-level await, and the
//! compiled modules each one becomes.
//!
//! The work is a breadth-first walk of the import graph, one wave at a time. A wave's loads and parses run on
//! parallel threads when there are enough of them to pay for the threads; small graphs stay on the calling thread.
//! Top-level await is then propagated backwards through the graph so a module that imports an async one is async
//! too, and finally every module that came as source is lowered and compiled, in parallel for a large enough graph.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

use psychoscript::{
    CompileOptions, CompiledModule, DEFAULT_MAX_SOURCE_BYTES, Diagnostic, DiagnosticKind,
    HostValue, Limits, Runtime,
};

use super::lower::{self, LowerKind, LoweredCode};
use super::{LoadedModule, ModuleError, ModuleLoader};

/// How many modules a wave needs before loading it on threads pays for the threads.
const AUTO_PARALLEL_MODULES: usize = 4;
/// How many bytes of source need lowering and compiling before threads pay for the threads.
const AUTO_PARALLEL_BYTES: usize = 16 * 1024;

/// How a graph's modules are compiled: the runtime that carries the compile stack budget and limits, and what is
/// known about the raw source limit to enforce before parsing.
///
/// Cloning is cheap and shares nothing mutable, so a wave can hand one to each of its threads.
#[derive(Clone)]
pub(crate) struct CompileConfig {
    /// Base runtime used for `compile_module_with`; it carries `compile_stack_bytes` and `limits`.
    base: Runtime,
    /// Known raw-source byte limit enforced before parsing.
    ///
    /// `Some(limit)` when limits were configured on the module system, or when there is no caller-supplied
    /// runtime whose own limit is the authority. `None` for a caller-supplied runtime without configured limits:
    /// it may have a raised or lowered `max_source_bytes`, which `base.compile_module_with` enforces directly,
    /// so no source is refused before parsing on a guess.
    pre_oxc_source_limit: Option<usize>,
    /// The limits to compile under, when they are known: adding the lowering overhead to them keeps a module right
    /// at the limit accepted. `None` alongside `pre_oxc_source_limit` being `None`, for the reason above.
    known_limits: Option<Limits>,
}

impl CompileConfig {
    /// The config for a graph compiled on behalf of a module system, optionally configured, and optionally with the
    /// embedder's runtime whose limits and stack budget then apply.
    pub(crate) fn for_modules(
        limits: Option<Limits>,
        compile_stack_bytes: Option<usize>,
        runtime: Option<&Runtime>,
    ) -> Self {
        let mut base = runtime.cloned().unwrap_or_else(Runtime::make);
        if let Some(bytes) = compile_stack_bytes {
            base = base.compile_stack_bytes(bytes);
        }
        match limits {
            Some(limits) => {
                let source_limit = limits.max_source_bytes.unwrap_or(DEFAULT_MAX_SOURCE_BYTES);
                Self {
                    base: base.limits(limits),
                    pre_oxc_source_limit: Some(source_limit),
                    known_limits: Some(limits),
                }
            }
            // The default runtime's own limit is what `compile_module_with` would enforce anyway, so it is known
            // here and can refuse a huge source before parsing it.
            None if runtime.is_none() => Self {
                base,
                pre_oxc_source_limit: Some(DEFAULT_MAX_SOURCE_BYTES),
                known_limits: Some(Limits::default()),
            },
            None => Self {
                base,
                pre_oxc_source_limit: None,
                known_limits: None,
            },
        }
    }

    /// Refuses a source over the known raw-source limit before it is parsed, as `Runtime::compile` would after:
    /// parsing costs memory and time by a source's size, so an oversized one should not reach the parser at all.
    fn check_source_limit(&self, code: &str, name: &str) -> Result<(), ModuleError> {
        let Some(limit) = self.pre_oxc_source_limit else {
            return Ok(());
        };
        if code.len() <= limit {
            return Ok(());
        }
        Err(ModuleError::Parse {
            name: name.to_owned(),
            diagnostic: Diagnostic {
                kind: DiagnosticKind::ParseError,
                message: format!("Program is larger than {limit} bytes.").into(),
                location: None,
                suggestions: Vec::new(),
            },
        })
    }

    /// Compiles lowered code whose raw source already passed `check_source_limit`.
    ///
    /// Lowering wraps a module in a factory, so its output is larger than its source: a module right at the limit
    /// would then be refused for bytes lowering added, not for its own size. The limit handed to the compiler
    /// carries exactly that overhead, so the boundary stays where the raw source put it.
    pub(crate) fn compile_lowered(
        &self,
        lowered: &str,
        raw_len: usize,
        name: &str,
        typescript: bool,
        line_offset: u32,
    ) -> Result<CompiledModule, ModuleError> {
        let compiler = match (self.pre_oxc_source_limit, self.known_limits) {
            (Some(limit), Some(mut limits)) => {
                let overhead = lowered.len().saturating_sub(raw_len);
                limits.max_source_bytes = Some(limit.saturating_add(overhead));
                self.base.clone().limits(limits)
            }
            _ => self.base.clone(),
        };
        compiler
            .compile_module_with(
                lowered,
                name,
                &CompileOptions::new()
                    .typescript(typescript)
                    .line_offset(line_offset),
            )
            .map_err(|diagnostic| ModuleError::Compile {
                name: name.to_owned(),
                diagnostic,
            })
    }
}

/// A compiled module of the graph, with its effective top-level await.
#[derive(Clone)]
pub(crate) struct CachedCompiled {
    pub module: CompiledModule,
    /// Kept with the module so a cache entry is complete; edges carry the flag the runtime reads.
    #[allow(dead_code)]
    pub has_tla: bool,
}

/// What an import specifier resolved to.
#[derive(Clone, Debug)]
pub(crate) enum ResolvedEdge {
    /// Not a module the loader knows: the host's own `require` answers it.
    Fallthrough,
    /// A compiled module, by id, with its effective top-level await.
    Compiled { id: String, has_tla: bool },
    /// A namespace over a value the host holds, by id.
    Value { id: String },
}

/// A fully discovered and compiled module graph, ready to be merged into a runtime's cache.
pub(crate) struct ResolvedGraph {
    /// The compiled modules, by id.
    pub compiled: HashMap<String, CachedCompiled>,
    /// The values a `Value` edge names, by id.
    pub values: HashMap<String, HostValue>,
    /// What each `(referrer, specifier)` resolved to.
    pub edges: HashMap<(String, String), ResolvedEdge>,
    /// Whether the entry (or dynamic root) is async, directly or through an import.
    pub root_has_tla: bool,
    /// The lowered entry, when the graph was built for an entry.
    pub entry_lowered: Option<LoweredCode>,
    /// The root module's id, when the graph was built for a dynamic root.
    pub root_id: Option<String>,
    /// How many modules and values were loaded.
    pub loaded_count: usize,
}

/// A source module waiting to be lowered and compiled.
#[derive(Clone)]
struct SourceSpec {
    code: String,
    typescript: bool,
}

/// What the loader gave for one edge, before the graph takes it in.
enum LoadedKind {
    Fallthrough,
    Compiled(CompiledModule),
    Value(HostValue),
    Source { code: String, typescript: bool },
}

struct LoadedEdge {
    id: Option<String>,
    children: Vec<String>,
    has_tla: bool,
    kind: LoadedKind,
}

/// Everything discovered so far.
#[derive(Default)]
struct Discovery {
    compiled: HashMap<String, CachedCompiled>,
    values: HashMap<String, HostValue>,
    edges: HashMap<(String, String), ResolvedEdge>,
    sources: HashMap<String, SourceSpec>,
    local_tla: HashMap<String, bool>,
    nodes: HashSet<String>,
}

/// Discovers, propagates top-level await through, and compiles the graph of an entry program.
pub(crate) fn prepare_entry_graph(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    entry_code: &str,
    entry_name: &str,
    entry_typescript: bool,
) -> Result<ResolvedGraph, ModuleError> {
    build(
        loader,
        config,
        entry_name,
        entry_code,
        entry_typescript,
        false,
    )
}

/// Discovers, propagates top-level await through, and compiles the graph of a module loaded at run time.
pub(crate) fn prepare_dynamic_root(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    id: String,
    code: String,
    typescript: bool,
) -> Result<ResolvedGraph, ModuleError> {
    build(loader, config, &id, &code, typescript, true)
}

fn build(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    root_name: &str,
    root_code: &str,
    root_typescript: bool,
    root_compiled: bool,
) -> Result<ResolvedGraph, ModuleError> {
    config.check_source_limit(root_code, root_name)?;
    let analysis = lower::analyze_module(root_code, root_name, root_typescript)?;
    let root_local_tla = analysis.local_has_tla;

    let mut state = Discovery::default();
    if root_compiled {
        state.nodes.insert(root_name.to_owned());
        state.local_tla.insert(root_name.to_owned(), root_local_tla);
        state.sources.insert(
            root_name.to_owned(),
            SourceSpec {
                code: root_code.to_owned(),
                typescript: root_typescript,
            },
        );
    }

    let root_referrer = if root_compiled { root_name } else { "" };
    let mut frontier: Vec<(String, String)> = analysis
        .static_imports
        .iter()
        .map(|specifier| (root_referrer.to_owned(), specifier.clone()))
        .collect();

    while !frontier.is_empty() {
        let wave = std::mem::take(&mut frontier);
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(wave.len());
        for (referrer, specifier) in wave {
            let key = (referrer, specifier);
            // An edge already resolved (or queued twice) is walked once.
            if state.edges.contains_key(&key) || !seen.insert(key.clone()) {
                continue;
            }
            pairs.push(key);
        }
        if pairs.is_empty() {
            continue;
        }

        let loaded = load_wave(loader, config, &pairs)?;
        let mut next: Vec<(String, String)> = Vec::new();
        for ((referrer, specifier), loaded) in pairs.into_iter().zip(loaded) {
            let LoadedEdge {
                id,
                children,
                has_tla,
                kind,
            } = loaded;
            let key = (referrer, specifier);
            let edge = match (kind, id) {
                (LoadedKind::Fallthrough, _) => ResolvedEdge::Fallthrough,
                (LoadedKind::Value(value), Some(id)) => {
                    state.values.insert(id.clone(), value);
                    ResolvedEdge::Value { id }
                }
                (LoadedKind::Compiled(module), Some(id)) => {
                    if state.nodes.insert(id.clone()) {
                        state.local_tla.insert(id.clone(), has_tla);
                        state
                            .compiled
                            .insert(id.clone(), CachedCompiled { module, has_tla });
                    }
                    ResolvedEdge::Compiled { id, has_tla }
                }
                (LoadedKind::Source { code, typescript }, Some(id)) => {
                    // A cycle lands here with the id already a node: it gets the edge, not a second walk of its
                    // children.
                    if state.nodes.insert(id.clone()) {
                        state.local_tla.insert(id.clone(), has_tla);
                        state
                            .sources
                            .insert(id.clone(), SourceSpec { code, typescript });
                        for child in children {
                            next.push((id.clone(), child));
                        }
                    }
                    ResolvedEdge::Compiled { id, has_tla }
                }
                // Only a `Fallthrough` has no id, and it is handled above.
                (_, None) => ResolvedEdge::Fallthrough,
            };
            state.edges.insert(key, edge);
        }
        frontier = next;
    }

    // Transitive top-level await: what imports an async module is async too, and so is what imports that.
    let effective = propagate(&state.edges, &state.nodes, &state.local_tla);
    for edge in state.edges.values_mut() {
        if let ResolvedEdge::Compiled { id, has_tla } = edge
            && let Some(effective) = effective.get(id)
        {
            *has_tla = *effective;
        }
    }
    let root_has_tla = if root_compiled {
        effective.get(root_name).copied().unwrap_or(root_local_tla)
    } else {
        root_local_tla
            || state.edges.iter().any(|((referrer, _), edge)| {
                referrer.as_str() == root_referrer
                    && matches!(edge, ResolvedEdge::Compiled { has_tla: true, .. })
            })
    };

    // Every source module is lowered against the final top-level await of what it imports, then compiled.
    let mut work: Vec<(String, SourceSpec, bool)> = state
        .sources
        .iter()
        .map(|(id, source)| {
            let has_tla = effective.get(id).copied().unwrap_or(false);
            (id.clone(), source.clone(), has_tla)
        })
        .collect();
    work.sort_by(|a, b| a.0.cmp(&b.0));

    let compiled = lower_and_compile(loader, config, &state.edges, &work)?;
    for (id, module) in compiled {
        let has_tla = effective.get(&id).copied().unwrap_or(false);
        state
            .compiled
            .insert(id, CachedCompiled { module, has_tla });
    }

    let entry_lowered = if root_compiled {
        None
    } else {
        let is_tla = |specifier: &str| dep_tla(&state.edges, root_referrer, specifier);
        Some(lower::lower_module(
            root_code,
            root_name,
            root_typescript,
            LowerKind::Entry,
            is_tla,
        )?)
    };

    Ok(ResolvedGraph {
        loaded_count: state.compiled.len() + state.values.len(),
        compiled: state.compiled,
        values: state.values,
        edges: state.edges,
        root_has_tla,
        entry_lowered,
        root_id: if root_compiled {
            Some(root_name.to_owned())
        } else {
            None
        },
    })
}

/// Marks every transitive importer of a module with top-level await as having it too, in O(V + E).
fn propagate(
    edges: &HashMap<(String, String), ResolvedEdge>,
    nodes: &HashSet<String>,
    local_tla: &HashMap<String, bool>,
) -> HashMap<String, bool> {
    let mut importers_of: HashMap<String, Vec<String>> = HashMap::new();
    for ((referrer, _), edge) in edges {
        if let ResolvedEdge::Compiled { id, .. } = edge
            && nodes.contains(referrer)
            && nodes.contains(id)
        {
            importers_of
                .entry(id.clone())
                .or_default()
                .push(referrer.clone());
        }
    }

    let mut effective: HashMap<String, bool> = nodes
        .iter()
        .map(|id| (id.clone(), local_tla.get(id).copied().unwrap_or(false)))
        .collect();
    let mut queue: VecDeque<String> = effective
        .iter()
        .filter(|(_, has_tla)| **has_tla)
        .map(|(id, _)| id.clone())
        .collect();
    while let Some(id) = queue.pop_front() {
        let Some(importers) = importers_of.get(&id) else {
            continue;
        };
        for importer in importers {
            let slot = effective.entry(importer.clone()).or_insert(false);
            if !*slot {
                *slot = true;
                queue.push_back(importer.clone());
            }
        }
    }
    effective
}

/// Whether `referrer`'s import of `specifier` names a module with top-level await.
fn dep_tla(
    edges: &HashMap<(String, String), ResolvedEdge>,
    referrer: &str,
    specifier: &str,
) -> bool {
    matches!(
        edges.get(&(referrer.to_owned(), specifier.to_owned())),
        Some(ResolvedEdge::Compiled { has_tla: true, .. })
    )
}

/// Lowers and compiles each source module, on threads when the work is big enough to pay for them.
///
/// Returns one `(id, module)` per work item, in order.
fn lower_and_compile(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    edges: &HashMap<(String, String), ResolvedEdge>,
    work: &[(String, SourceSpec, bool)],
) -> Result<Vec<(String, CompiledModule)>, ModuleError> {
    if work.is_empty() {
        return Ok(Vec::new());
    }
    let total_bytes: usize = work.iter().map(|(_, source, _)| source.code.len()).sum();
    let parallel = !cfg!(target_arch = "wasm32")
        && (work.len() >= AUTO_PARALLEL_MODULES || total_bytes >= AUTO_PARALLEL_BYTES);
    let parallelism = available_parallelism();
    if !parallel || parallelism <= 1 {
        let mut compiled = Vec::with_capacity(work.len());
        for (id, source, has_tla) in work {
            let module = compile_source(config, id, source, *has_tla, edges)?;
            loader.on_compiled(id, &module, *has_tla);
            compiled.push((id.clone(), module));
        }
        return Ok(compiled);
    }

    let next = AtomicUsize::new(0);
    let workers = parallelism.min(work.len());
    let mut done: Vec<(usize, Result<CompiledModule, ModuleError>)> =
        Vec::with_capacity(work.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next = &next;
            handles.push(scope.spawn(move || {
                let mut made = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((id, source, has_tla)) = work.get(index) else {
                        break;
                    };
                    let result = compile_source(config, id, source, *has_tla, edges);
                    if let Ok(module) = &result {
                        loader.on_compiled(id, module, *has_tla);
                    }
                    made.push((index, result));
                }
                made
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(made) => done.extend(made),
                Err(_) => done.push((
                    usize::MAX,
                    Err(ModuleError::Internal(
                        "a module compilation thread panicked".to_owned(),
                    )),
                )),
            }
        }
    });
    if done.len() != work.len() {
        return Err(ModuleError::Internal(
            "module compilation did not finish".to_owned(),
        ));
    }
    done.sort_by_key(|(index, _)| *index);
    let mut compiled = Vec::with_capacity(work.len());
    for (index, result) in done {
        let module = result?;
        let id = work
            .get(index)
            .map(|(id, _, _)| id.clone())
            .ok_or_else(|| ModuleError::Internal("module compilation lost its place".to_owned()))?;
        compiled.push((id, module));
    }
    Ok(compiled)
}

fn compile_source(
    config: &CompileConfig,
    id: &str,
    source: &SourceSpec,
    has_tla: bool,
    edges: &HashMap<(String, String), ResolvedEdge>,
) -> Result<CompiledModule, ModuleError> {
    let is_tla = |specifier: &str| dep_tla(edges, id, specifier);
    let lowered = lower::lower_module(
        &source.code,
        id,
        source.typescript,
        LowerKind::Module { has_tla },
        is_tla,
    )?;
    config.compile_lowered(
        &lowered.code,
        source.code.len(),
        id,
        source.typescript,
        lowered.prologue_lines,
    )
}

/// Loads one edge: the loader's answer, and for source, its static imports and local top-level await.
fn load_edge(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    referrer: &str,
    specifier: &str,
) -> Result<LoadedEdge, ModuleError> {
    let loader_referrer = if referrer.is_empty() {
        None
    } else {
        Some(referrer)
    };
    match loader.load(loader_referrer, specifier) {
        Ok(None) => Ok(LoadedEdge {
            id: None,
            children: Vec::new(),
            has_tla: false,
            kind: LoadedKind::Fallthrough,
        }),
        Ok(Some(LoadedModule::Value { id, value })) => Ok(LoadedEdge {
            id: Some(id),
            children: Vec::new(),
            has_tla: false,
            kind: LoadedKind::Value(value),
        }),
        Ok(Some(LoadedModule::Compiled {
            id,
            module,
            has_tla,
        })) => Ok(LoadedEdge {
            id: Some(id),
            children: Vec::new(),
            has_tla,
            kind: LoadedKind::Compiled(module),
        }),
        Ok(Some(LoadedModule::Source {
            id,
            code,
            typescript,
        })) => {
            config.check_source_limit(&code, &id)?;
            let analysis = lower::analyze_module(&code, &id, typescript)?;
            Ok(LoadedEdge {
                id: Some(id),
                children: analysis.static_imports,
                has_tla: analysis.local_has_tla,
                kind: LoadedKind::Source { code, typescript },
            })
        }
        Err(message) => Err(ModuleError::Load {
            referrer: loader_referrer.map(str::to_owned),
            specifier: specifier.to_owned(),
            message,
        }),
    }
}

/// Loads and analyzes a wave of edges, on threads when the wave is big enough to pay for them.
fn load_wave(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    pairs: &[(String, String)],
) -> Result<Vec<LoadedEdge>, ModuleError> {
    let parallelism = available_parallelism();
    if pairs.len() < AUTO_PARALLEL_MODULES || cfg!(target_arch = "wasm32") || parallelism <= 1 {
        return pairs
            .iter()
            .map(|(referrer, specifier)| load_edge(loader, config, referrer, specifier))
            .collect();
    }

    let next = AtomicUsize::new(0);
    let workers = parallelism.min(pairs.len());
    let mut done: Vec<(usize, Result<LoadedEdge, ModuleError>)> = Vec::with_capacity(pairs.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next = &next;
            handles.push(scope.spawn(move || {
                let mut loaded = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((referrer, specifier)) = pairs.get(index) else {
                        break;
                    };
                    loaded.push((index, load_edge(loader, config, referrer, specifier)));
                }
                loaded
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(loaded) => done.extend(loaded),
                Err(_) => done.push((
                    usize::MAX,
                    Err(ModuleError::Internal(
                        "a module loading thread panicked".to_owned(),
                    )),
                )),
            }
        }
    });
    if done.len() != pairs.len() {
        return Err(ModuleError::Internal(
            "module loading did not finish".to_owned(),
        ));
    }
    done.sort_by_key(|(index, _)| *index);
    let mut loaded = Vec::with_capacity(pairs.len());
    for (index, result) in done {
        let edge = result?;
        if index >= pairs.len() {
            return Err(ModuleError::Internal(
                "module loading lost its place".to_owned(),
            ));
        }
        loaded.push(edge);
    }
    Ok(loaded)
}

fn available_parallelism() -> usize {
    if cfg!(target_arch = "wasm32") {
        1
    } else {
        std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1)
    }
}
