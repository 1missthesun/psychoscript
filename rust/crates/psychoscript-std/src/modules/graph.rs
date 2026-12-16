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

use super::lower::{self, LowerKind, LoweredCode, StaticImport};
use super::{
    ImportKind, LoadedModule, ModuleError, ModuleLoader, load_with_kind, with_import_kind,
};

/// How many modules a wave needs before loading it on threads pays for the threads.
const AUTO_PARALLEL_MODULES: usize = 4;
/// How many bytes of source need lowering and compiling before threads pay for the threads.
const AUTO_PARALLEL_BYTES: usize = 16 * 1024;
/// Fixed byte allowance added on top of `max_source_bytes` for module lowering wrappers (factory prologue,
/// import loads, export getters), bounding quadratic expansion while still permitting normal modules right
/// at `max_source_bytes`.
const LOWERING_BASE_OVERHEAD: usize = 4096;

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
    pub(crate) fn runtime(&self) -> &Runtime {
        &self.base
    }

    pub(crate) fn check_source_limit(&self, code: &str, name: &str) -> Result<(), ModuleError> {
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

    /// Refuses lowered code whose expansion over its raw source exceeds the bounded lowering allowance.
    pub(crate) fn check_lowered_limit(
        &self,
        lowered: &str,
        raw_len: usize,
        name: &str,
    ) -> Result<(), ModuleError> {
        let Some(limit) = self.pre_oxc_source_limit else {
            return Ok(());
        };
        let max_overhead = limit.saturating_add(LOWERING_BASE_OVERHEAD);
        let overhead = lowered.len().saturating_sub(raw_len);
        if overhead <= max_overhead {
            return Ok(());
        }
        let max_lowered = raw_len.saturating_add(max_overhead);
        Err(ModuleError::Parse {
            name: name.to_owned(),
            diagnostic: Diagnostic {
                kind: DiagnosticKind::ParseError,
                message: format!("Lowered program is larger than {max_lowered} bytes.").into(),
                location: None,
                suggestions: Vec::new(),
            },
        })
    }

    /// Compiles lowered code whose raw source already passed `check_source_limit`.
    ///
    /// Lowering wraps a module in a factory, so its output is larger than its source: a module right at the limit
    /// would then be refused for bytes lowering added, not for its own size. The limit handed to the compiler
    /// carries that overhead up to `limit + LOWERING_BASE_OVERHEAD`, keeping normal modules at the raw-source
    /// boundary while rejecting pathological lowering expansion.
    pub(crate) fn compile_lowered(
        &self,
        lowered: &str,
        raw_len: usize,
        name: &str,
        typescript: bool,
        line_offset: u32,
        positions: &psychoscript::PositionMap,
    ) -> Result<CompiledModule, ModuleError> {
        self.check_lowered_limit(lowered, raw_len, name)?;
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
                    .line_offset(line_offset)
                    .positions(positions.clone()),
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
    /// The compiled modules, by id and kind.
    pub compiled: HashMap<(String, ImportKind), CachedCompiled>,
    /// The values a `Value` edge names, by id.
    pub values: HashMap<String, HostValue>,
    /// What each `(referrer, specifier, kind)` resolved to.
    pub edges: HashMap<(String, String, ImportKind), ResolvedEdge>,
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

/// A JSON module's text waiting to be compiled, with whether the loader asked to be told of the compilation.
#[derive(Clone)]
struct JsonSourceSpec {
    code: String,
    kind_aware: bool,
}

/// A module waiting to be compiled, lowered first when it is JavaScript.
enum CompileItem {
    Js {
        id: String,
        source: SourceSpec,
        has_tla: bool,
    },
    Json {
        id: String,
        source: JsonSourceSpec,
    },
}

impl CompileItem {
    /// The id and kind this item compiles to.
    fn key(&self) -> (&str, ImportKind) {
        match self {
            CompileItem::Js { id, .. } => (id, ImportKind::Js),
            CompileItem::Json { id, .. } => (id, ImportKind::Json),
        }
    }

    /// The raw source length, for deciding whether threads pay for the work.
    fn code_len(&self) -> usize {
        match self {
            CompileItem::Js { source, .. } => source.code.len(),
            CompileItem::Json { source, .. } => source.code.len(),
        }
    }
}

/// What the loader gave for one edge, before the graph takes it in.
enum LoadedKind {
    Fallthrough,
    Compiled(CompiledModule),
    Value(HostValue),
    Source { code: String, typescript: bool },
    JsonSource { code: String, kind_aware: bool },
}

struct LoadedEdge {
    id: Option<String>,
    children: Vec<StaticImport>,
    has_tla: bool,
    kind: LoadedKind,
}

/// Everything discovered so far.
#[derive(Default)]
struct Discovery {
    compiled: HashMap<(String, ImportKind), CachedCompiled>,
    values: HashMap<String, HostValue>,
    edges: HashMap<(String, String, ImportKind), ResolvedEdge>,
    sources: HashMap<String, SourceSpec>,
    json_sources: HashMap<String, JsonSourceSpec>,
    local_tla: HashMap<String, bool>,
    nodes: HashSet<(String, ImportKind)>,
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
    let analysis = lower::analyze_module(&config.base, root_code, root_name, root_typescript)?;
    let root_local_tla = analysis.local_has_tla;

    let mut state = Discovery::default();
    if root_compiled {
        state.nodes.insert((root_name.to_owned(), ImportKind::Js));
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
    let mut frontier: Vec<(String, String, ImportKind)> = analysis
        .static_imports
        .iter()
        .map(|import| {
            (
                root_referrer.to_owned(),
                import.specifier.clone(),
                import.kind,
            )
        })
        .collect();

    while !frontier.is_empty() {
        let wave = std::mem::take(&mut frontier);
        let mut seen: HashSet<(String, String, ImportKind)> = HashSet::new();
        let mut pairs: Vec<(String, String, ImportKind)> = Vec::with_capacity(wave.len());
        for key in wave {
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
        let mut next: Vec<(String, String, ImportKind)> = Vec::new();
        for ((referrer, specifier, kind), loaded) in pairs.into_iter().zip(loaded) {
            let LoadedEdge {
                id,
                children,
                has_tla,
                kind: loaded_kind,
            } = loaded;
            let edge = match (loaded_kind, id) {
                (LoadedKind::Fallthrough, _) => ResolvedEdge::Fallthrough,
                (LoadedKind::Value(value), Some(id)) => {
                    state.values.insert(id.clone(), value);
                    ResolvedEdge::Value { id }
                }
                (LoadedKind::Compiled(module), Some(id)) => {
                    if state.nodes.insert((id.clone(), kind)) {
                        state.local_tla.insert(id.clone(), has_tla);
                        state
                            .compiled
                            .insert((id.clone(), kind), CachedCompiled { module, has_tla });
                    }
                    ResolvedEdge::Compiled { id, has_tla }
                }
                (LoadedKind::Source { code, typescript }, Some(id)) => {
                    // A cycle lands here with the id already a node: it gets the edge, not a second walk of its
                    // children.
                    if state.nodes.insert((id.clone(), ImportKind::Js)) {
                        state.local_tla.insert(id.clone(), has_tla);
                        state
                            .sources
                            .insert(id.clone(), SourceSpec { code, typescript });
                        for child in children {
                            next.push((id.clone(), child.specifier, child.kind));
                        }
                    }
                    ResolvedEdge::Compiled { id, has_tla }
                }
                (LoadedKind::JsonSource { code, kind_aware }, Some(id)) => {
                    if state.nodes.insert((id.clone(), ImportKind::Json)) {
                        state
                            .json_sources
                            .insert(id.clone(), JsonSourceSpec { code, kind_aware });
                    }
                    ResolvedEdge::Compiled { id, has_tla: false }
                }
                // Only a `Fallthrough` has no id, and it is handled above.
                (_, None) => ResolvedEdge::Fallthrough,
            };
            state.edges.insert((referrer, specifier, kind), edge);
        }
        frontier = next;
    }

    // Transitive top-level await: what imports an async module is async too, and so is what imports that. Only
    // JavaScript has top-level await, so JSON modules and the edges that name them are left out.
    let effective = propagate(&state.edges, &state.nodes, &state.local_tla);
    for ((_, _, kind), edge) in state.edges.iter_mut() {
        if *kind != ImportKind::Js {
            continue;
        }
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
            || state.edges.iter().any(|((referrer, _, kind), edge)| {
                referrer.as_str() == root_referrer
                    && *kind == ImportKind::Js
                    && matches!(edge, ResolvedEdge::Compiled { has_tla: true, .. })
            })
    };

    // Every source module is lowered against the final top-level await of what it imports, then compiled, and
    // every JSON module is compiled from its text.
    let mut work: Vec<CompileItem> = state
        .sources
        .iter()
        .map(|(id, source)| CompileItem::Js {
            id: id.clone(),
            source: source.clone(),
            has_tla: effective.get(id).copied().unwrap_or(false),
        })
        .chain(
            state
                .json_sources
                .iter()
                .map(|(id, source)| CompileItem::Json {
                    id: id.clone(),
                    source: source.clone(),
                }),
        )
        .collect();
    work.sort_by(|a, b| a.key().cmp(&b.key()));

    let compiled = lower_and_compile(loader, config, &state.edges, &work)?;
    for ((id, kind), module) in compiled {
        let has_tla = match kind {
            ImportKind::Js => effective.get(&id).copied().unwrap_or(false),
            ImportKind::Json => false,
        };
        state
            .compiled
            .insert((id, kind), CachedCompiled { module, has_tla });
    }

    let entry_lowered = if root_compiled {
        None
    } else {
        let is_tla = |specifier: &str| dep_tla(&state.edges, root_referrer, specifier);
        let lowered = lower::lower_module(
            &config.base,
            root_code,
            root_name,
            root_typescript,
            LowerKind::Entry,
            is_tla,
        )?;
        config.check_lowered_limit(&lowered.code, root_code.len(), root_name)?;
        Some(lowered)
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
    edges: &HashMap<(String, String, ImportKind), ResolvedEdge>,
    nodes: &HashSet<(String, ImportKind)>,
    local_tla: &HashMap<String, bool>,
) -> HashMap<String, bool> {
    let js_nodes: HashSet<&str> = nodes
        .iter()
        .filter_map(|(id, kind)| (*kind == ImportKind::Js).then_some(id.as_str()))
        .collect();
    let mut importers_of: HashMap<String, Vec<String>> = HashMap::new();
    for ((referrer, _, kind), edge) in edges {
        if *kind != ImportKind::Js {
            continue;
        }
        if let ResolvedEdge::Compiled { id, .. } = edge
            && js_nodes.contains(referrer.as_str())
            && js_nodes.contains(id.as_str())
        {
            importers_of
                .entry(id.clone())
                .or_default()
                .push(referrer.clone());
        }
    }

    let mut effective: HashMap<String, bool> = nodes
        .iter()
        .filter(|(_, kind)| *kind == ImportKind::Js)
        .map(|(id, _)| (id.clone(), local_tla.get(id).copied().unwrap_or(false)))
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
    edges: &HashMap<(String, String, ImportKind), ResolvedEdge>,
    referrer: &str,
    specifier: &str,
) -> bool {
    matches!(
        edges.get(&(referrer.to_owned(), specifier.to_owned(), ImportKind::Js)),
        Some(ResolvedEdge::Compiled { has_tla: true, .. })
    )
}

/// A compiled module with the id and kind it is cached under.
type KeyedModule = ((String, ImportKind), CompiledModule);

/// Lowers and compiles each item, on threads when the work is big enough to pay for them.
///
/// Returns one `((id, kind), module)` per work item, in order.
fn lower_and_compile(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    edges: &HashMap<(String, String, ImportKind), ResolvedEdge>,
    work: &[CompileItem],
) -> Result<Vec<KeyedModule>, ModuleError> {
    if work.is_empty() {
        return Ok(Vec::new());
    }
    let total_bytes: usize = work.iter().map(CompileItem::code_len).sum();
    let parallel = !cfg!(target_arch = "wasm32")
        && (work.len() >= AUTO_PARALLEL_MODULES || total_bytes >= AUTO_PARALLEL_BYTES);
    let parallelism = available_parallelism();
    if !parallel || parallelism <= 1 {
        let mut compiled = Vec::with_capacity(work.len());
        for item in work {
            compiled.push(compile_item(loader, config, item, edges)?);
        }
        return Ok(compiled);
    }

    let next = AtomicUsize::new(0);
    let workers = parallelism.min(work.len());
    let mut done: Vec<(usize, Result<KeyedModule, ModuleError>)> = Vec::with_capacity(work.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let next = &next;
            handles.push(scope.spawn(move || {
                let mut made = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = work.get(index) else {
                        break;
                    };
                    made.push((index, compile_item(loader, config, item, edges)));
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
        let item = result?;
        if index >= work.len() {
            return Err(ModuleError::Internal(
                "module compilation lost its place".to_owned(),
            ));
        }
        compiled.push(item);
    }
    Ok(compiled)
}

/// Compiles one item and tells the loader, under the kind it was compiled as, what it became.
fn compile_item(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    item: &CompileItem,
    edges: &HashMap<(String, String, ImportKind), ResolvedEdge>,
) -> Result<KeyedModule, ModuleError> {
    match item {
        CompileItem::Js {
            id,
            source,
            has_tla,
        } => {
            let module = compile_source(config, id, source, *has_tla, edges)?;
            with_import_kind(ImportKind::Js, || loader.on_compiled(id, &module, *has_tla));
            Ok(((id.clone(), ImportKind::Js), module))
        }
        CompileItem::Json { id, source } => {
            let module = compile_json_module(config, id, &source.code)?;
            if source.kind_aware {
                with_import_kind(ImportKind::Json, || loader.on_compiled(id, &module, false));
            }
            Ok(((id.clone(), ImportKind::Json), module))
        }
    }
}

fn compile_source(
    config: &CompileConfig,
    id: &str,
    source: &SourceSpec,
    has_tla: bool,
    edges: &HashMap<(String, String, ImportKind), ResolvedEdge>,
) -> Result<CompiledModule, ModuleError> {
    let is_tla = |specifier: &str| dep_tla(edges, id, specifier);
    let lowered = lower::lower_module(
        &config.base,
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
        &lowered.positions,
    )
}

/// Validates a JSON module's text and compiles it into a factory with one default export.
pub(crate) fn validate_and_compile_json(
    config: &CompileConfig,
    id: &str,
    code: &str,
) -> Result<CompiledModule, ModuleError> {
    config.check_source_limit(code, id)?;
    validate_json_source(code, id)?;
    compile_json_module(config, id, code)
}

/// Maximum nesting depth accepted for a JSON module, matching the VM's `JSON.parse` limit.
const MAX_JSON_DEPTH: usize = 512;

/// Refuses text that is not valid RFC 8259 / ECMA-262 JSON without building a parse tree or recursing on the
/// native stack, naming the exact 1-based line and UTF-16 column where parsing stopped.
#[derive(Clone, Copy)]
enum JsonContainer {
    Object,
    Array,
}

fn validate_json_source(code: &str, name: &str) -> Result<(), ModuleError> {
    let bytes = code.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<JsonContainer> = Vec::new();

    let fail = |offset: usize, reason: &str| -> ModuleError {
        let (line, column) = lower::line_column(code, offset.min(u32::MAX as usize) as u32);
        ModuleError::Parse {
            name: name.to_owned(),
            diagnostic: Diagnostic {
                kind: DiagnosticKind::ParseError,
                message: format!(
                    "SyntaxError: Invalid JSON in \"{name}\": {reason}\n    at {name}:{line}:{column}"
                )
                .into(),
                location: Some((line, column)),
                suggestions: Vec::new(),
            },
        }
    };

    let skip_ws = |pos: &mut usize| {
        while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\n' | b'\r') {
            *pos += 1;
        }
    };

    let scan_string = |pos: &mut usize| -> Result<(), ModuleError> {
        // Caller verified bytes[*pos] == b'"'.
        *pos += 1;
        while *pos < bytes.len() {
            match bytes[*pos] {
                b'"' => {
                    *pos += 1;
                    return Ok(());
                }
                b'\\' => {
                    *pos += 1;
                    let Some(&esc) = bytes.get(*pos) else {
                        return Err(fail(*pos, "unterminated escape in string"));
                    };
                    *pos += 1;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            for _ in 0..4 {
                                match bytes.get(*pos) {
                                    Some(b) if b.is_ascii_hexdigit() => *pos += 1,
                                    _ => {
                                        return Err(fail(*pos, "invalid unicode escape in string"));
                                    }
                                }
                            }
                        }
                        _ => return Err(fail(*pos - 1, "invalid escape sequence in string")),
                    }
                }
                0x00..=0x1f => return Err(fail(*pos, "unescaped control character in string")),
                _ => *pos += 1,
            }
        }
        Err(fail(*pos, "unterminated string"))
    };

    loop {
        skip_ws(&mut i);
        let Some(&byte) = bytes.get(i) else {
            return Err(fail(i, "unexpected end of JSON input"));
        };
        match byte {
            b'{' => {
                if stack.len() >= MAX_JSON_DEPTH {
                    return Err(fail(i, "JSON nesting depth exceeds maximum"));
                }
                i += 1;
                skip_ws(&mut i);
                if bytes.get(i) == Some(&b'}') {
                    i += 1;
                } else {
                    if bytes.get(i) != Some(&b'"') {
                        return Err(fail(i, "expected property name or '}' in JSON object"));
                    }
                    scan_string(&mut i)?;
                    skip_ws(&mut i);
                    if bytes.get(i) != Some(&b':') {
                        return Err(fail(i, "expected ':' after property name in JSON object"));
                    }
                    i += 1;
                    stack.push(JsonContainer::Object);
                    continue;
                }
            }
            b'[' => {
                if stack.len() >= MAX_JSON_DEPTH {
                    return Err(fail(i, "JSON nesting depth exceeds maximum"));
                }
                i += 1;
                skip_ws(&mut i);
                if bytes.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    stack.push(JsonContainer::Array);
                    continue;
                }
            }
            b'"' => scan_string(&mut i)?,
            b't' => {
                if bytes[i..].starts_with(b"true") {
                    i += 4;
                } else {
                    return Err(fail(i, "unexpected token"));
                }
            }
            b'f' => {
                if bytes[i..].starts_with(b"false") {
                    i += 5;
                } else {
                    return Err(fail(i, "unexpected token"));
                }
            }
            b'n' => {
                if bytes[i..].starts_with(b"null") {
                    i += 4;
                } else {
                    return Err(fail(i, "unexpected token"));
                }
            }
            b'-' | b'0'..=b'9' => {
                if bytes[i] == b'-' {
                    i += 1;
                }
                let int_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == int_start || (bytes[int_start] == b'0' && i - int_start > 1) {
                    return Err(fail(int_start, "invalid number"));
                }
                if bytes.get(i) == Some(&b'.') {
                    i += 1;
                    let frac_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == frac_start {
                        return Err(fail(frac_start, "invalid number"));
                    }
                }
                if matches!(bytes.get(i), Some(b'e' | b'E')) {
                    i += 1;
                    if matches!(bytes.get(i), Some(b'+' | b'-')) {
                        i += 1;
                    }
                    let exp_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == exp_start {
                        return Err(fail(exp_start, "invalid number"));
                    }
                }
            }
            _ => return Err(fail(i, "unexpected token")),
        }

        loop {
            skip_ws(&mut i);
            match stack.last().copied() {
                None => {
                    return if i == bytes.len() {
                        Ok(())
                    } else {
                        Err(fail(i, "unexpected non-whitespace character after JSON"))
                    };
                }
                Some(JsonContainer::Array) => match bytes.get(i) {
                    Some(b']') => {
                        i += 1;
                        stack.pop();
                    }
                    Some(b',') => {
                        i += 1;
                        break;
                    }
                    _ => return Err(fail(i, "expected ',' or ']' after array element")),
                },
                Some(JsonContainer::Object) => match bytes.get(i) {
                    Some(b'}') => {
                        i += 1;
                        stack.pop();
                    }
                    Some(b',') => {
                        i += 1;
                        skip_ws(&mut i);
                        if bytes.get(i) != Some(&b'"') {
                            return Err(fail(i, "expected property name after ',' in JSON object"));
                        }
                        scan_string(&mut i)?;
                        skip_ws(&mut i);
                        if bytes.get(i) != Some(&b':') {
                            return Err(fail(i, "expected ':' after property name in JSON object"));
                        }
                        i += 1;
                        break;
                    }
                    _ => return Err(fail(i, "expected ',' or '}' after object property")),
                },
            }
        }
    }
}

/// Compiles JSON text into the factory the module runtime evaluates: the parsed value as the default export.
fn compile_json_module(
    config: &CompileConfig,
    id: &str,
    code: &str,
) -> Result<CompiledModule, ModuleError> {
    let literal = serde_json::to_string(code).map_err(|error| {
        ModuleError::Internal(format!("cannot encode JSON module \"{id}\": {error}"))
    })?;
    // Escape Unicode line terminators so the emitted factory stays on a single line.
    let literal = literal
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let factory = format!(
        "\"use strict\";return function(__ps_e,__ps_p,__ps_d){{const __ps_v=__ps_p({literal});__ps_d(__ps_e,\"default\",{{enumerable:true,configurable:false,get(){{return __ps_v;}}}});}};"
    );
    config.compile_lowered(
        &factory,
        code.len(),
        id,
        false,
        0,
        &psychoscript::PositionMap::default(),
    )
}

/// Loads one edge: the loader's answer, and for source, its static imports and local top-level await.
fn load_edge(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    referrer: &str,
    specifier: &str,
    kind: ImportKind,
) -> Result<LoadedEdge, ModuleError> {
    let loader_referrer = if referrer.is_empty() {
        None
    } else {
        Some(referrer)
    };
    let load_error = |message: String| ModuleError::Load {
        referrer: loader_referrer.map(str::to_owned),
        specifier: specifier.to_owned(),
        message,
    };
    let outcome = load_with_kind(loader, loader_referrer, specifier, kind);
    match (kind, outcome.loaded) {
        (_, Err(message)) => Err(load_error(message)),
        (ImportKind::Json, Ok(None)) => Err(load_error(format!(
            "Cannot import host module \"{specifier}\" as JSON."
        ))),
        (ImportKind::Json, Ok(Some(LoadedModule::Value { id, .. }))) => Err(load_error(format!(
            "Cannot import host value module \"{id}\" as JSON."
        ))),
        (ImportKind::Json, Ok(Some(LoadedModule::Compiled { id, module, .. }))) => {
            if !outcome.cached_json {
                return Err(load_error(format!(
                    "Cannot import precompiled module \"{id}\" as JSON."
                )));
            }
            Ok(LoadedEdge {
                id: Some(id),
                children: Vec::new(),
                has_tla: false,
                kind: LoadedKind::Compiled(module),
            })
        }
        (ImportKind::Json, Ok(Some(LoadedModule::Source { id, code, .. }))) => {
            config.check_source_limit(&code, &id)?;
            validate_json_source(&code, &id)?;
            Ok(LoadedEdge {
                id: Some(id),
                children: Vec::new(),
                has_tla: false,
                kind: LoadedKind::JsonSource {
                    code,
                    kind_aware: outcome.kind_aware,
                },
            })
        }
        (ImportKind::Js, Ok(None)) => Ok(LoadedEdge {
            id: None,
            children: Vec::new(),
            has_tla: false,
            kind: LoadedKind::Fallthrough,
        }),
        (ImportKind::Js, Ok(Some(LoadedModule::Value { id, value }))) => Ok(LoadedEdge {
            id: Some(id),
            children: Vec::new(),
            has_tla: false,
            kind: LoadedKind::Value(value),
        }),
        (
            ImportKind::Js,
            Ok(Some(LoadedModule::Compiled {
                id,
                module,
                has_tla,
            })),
        ) => Ok(LoadedEdge {
            id: Some(id),
            children: Vec::new(),
            has_tla,
            kind: LoadedKind::Compiled(module),
        }),
        (
            ImportKind::Js,
            Ok(Some(LoadedModule::Source {
                id,
                code,
                typescript,
            })),
        ) => {
            config.check_source_limit(&code, &id)?;
            let analysis = lower::analyze_module(&config.base, &code, &id, typescript)?;
            Ok(LoadedEdge {
                id: Some(id),
                children: analysis.static_imports,
                has_tla: analysis.local_has_tla,
                kind: LoadedKind::Source { code, typescript },
            })
        }
    }
}

/// Loads and analyzes a wave of edges, on threads when the wave is big enough to pay for them.
fn load_wave(
    loader: &dyn ModuleLoader,
    config: &CompileConfig,
    pairs: &[(String, String, ImportKind)],
) -> Result<Vec<LoadedEdge>, ModuleError> {
    let parallelism = available_parallelism();
    if pairs.len() < AUTO_PARALLEL_MODULES || cfg!(target_arch = "wasm32") || parallelism <= 1 {
        return pairs
            .iter()
            .map(|(referrer, specifier, kind)| {
                load_edge(loader, config, referrer, specifier, *kind)
            })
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
                    let Some((referrer, specifier, kind)) = pairs.get(index) else {
                        break;
                    };
                    loaded.push((index, load_edge(loader, config, referrer, specifier, *kind)));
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
