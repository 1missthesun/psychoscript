//! Where modules come from: the loaders an embedder gets out of the box.
//!
//! [`MemoryLoader`] keeps a program's modules in memory: tests, generated code, and hosts that hand a run its
//! files instead of a directory use it. [`FsLoader`] reads them from one or more ordered directories, confined to
//! an [`FsScope`], and remembers what each file compiled to for as long as its length and modification time stay
//! the same. A loader may also be given a hook of its own for the specifiers the default rules do not describe.
//!
//! Both leave the rest of the runtime alone: a bare specifier neither knows (`"std:fs"`, `"node:url"`, `"url"`)
//! answers [`Ok(None)`](ModuleLoader::load), so the built-in globals and aliases answer it instead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::SystemTime;

use psychoscript::{CompiledModule, HostValue};

use super::{
    ImportKind, LoadedModule, ModuleLoader, current_import_kind, mark_cached_json, mark_kind_aware,
};
use crate::scope::{Digest, FsScope, canonicalize_loose, normalize};

/// The modules a run's loader has in memory.
///
/// Cloning one is cheap: every clone shares the same modules, and the same compilations, behind one lock.
#[derive(Clone, Default)]
pub struct MemoryLoader {
    state: Arc<RwLock<MemoryState>>,
}

/// What a [`MemoryLoader`] holds: its modules by the key each is stored under.
#[derive(Default)]
struct MemoryState {
    entries: BTreeMap<String, MemoryEntry>,
}

/// One module in a [`MemoryLoader`].
enum MemoryEntry {
    /// Text, and what it last compiled to as each kind of module: `None` until a run compiles it, and cleared
    /// whenever new text arrives, so the cache never outlives the source it was made from.
    Source {
        code: String,
        typescript: bool,
        compiled: Option<(CompiledModule, bool)>,
        /// True only after `load` handed out this exact source as JavaScript; cleared on any mutation so a
        /// stale `on_compiled` from an earlier concurrent compilation cannot overwrite newer source.
        compiled_allowed: bool,
        compiled_json: Option<CompiledModule>,
        /// True only after `load` handed out this exact source as JSON, on the same terms.
        compiled_json_allowed: bool,
    },
    /// A module the embedder compiled itself.
    Compiled {
        module: CompiledModule,
        has_tla: bool,
    },
    /// A value a run imports as it is, such as a host namespace.
    Value { value: HostValue },
}

impl MemoryLoader {
    /// A loader with no modules.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a JavaScript module.
    pub fn with_source(self, id: impl Into<String>, code: impl Into<String>) -> Self {
        self.insert_source(id, code);
        self
    }

    /// Adds a TypeScript module, whose types are erased before it runs.
    pub fn with_ts(self, id: impl Into<String>, code: impl Into<String>) -> Self {
        self.insert_ts(id, code);
        self
    }

    /// Adds a module the embedder compiled, and whether it awaits at its top level.
    pub fn with_compiled(
        self,
        id: impl Into<String>,
        module: CompiledModule,
        has_tla: bool,
    ) -> Self {
        self.insert_compiled(id, module, has_tla);
        self
    }

    /// Adds a value a run imports as it is.
    pub fn with_value(self, id: impl Into<String>, value: HostValue) -> Self {
        self.insert_value(id, value);
        self
    }

    /// Adds a JavaScript module.
    pub fn insert_source(&self, id: impl Into<String>, code: impl Into<String>) {
        let code = code.into();
        self.insert(
            id.into(),
            MemoryEntry::Source {
                code,
                typescript: false,
                compiled: None,
                compiled_allowed: false,
                compiled_json: None,
                compiled_json_allowed: false,
            },
            true,
        );
    }

    /// Adds a TypeScript module, whose types are erased before it runs.
    pub fn insert_ts(&self, id: impl Into<String>, code: impl Into<String>) {
        let code = code.into();
        self.insert(
            id.into(),
            MemoryEntry::Source {
                code,
                typescript: true,
                compiled: None,
                compiled_allowed: false,
                compiled_json: None,
                compiled_json_allowed: false,
            },
            true,
        );
    }

    /// Adds a module the embedder compiled, and whether it awaits at its top level.
    pub fn insert_compiled(&self, id: impl Into<String>, module: CompiledModule, has_tla: bool) {
        self.insert(id.into(), MemoryEntry::Compiled { module, has_tla }, true);
    }

    /// Adds a value a run imports as it is.
    pub fn insert_value(&self, id: impl Into<String>, value: HostValue) {
        self.insert(id.into(), MemoryEntry::Value { value }, true);
    }

    /// Stores one module, after dropping every compiled module when the entry is new text: a compilation
    /// depends on the text alone, but keeping it past an insertion would let a graph that changed be served
    /// from the old one.
    fn insert(&self, id: String, entry: MemoryEntry, invalidate: bool) {
        let mut state = self.state_mut();
        if invalidate {
            for stored in state.entries.values_mut() {
                if let MemoryEntry::Source {
                    compiled,
                    compiled_allowed,
                    compiled_json,
                    compiled_json_allowed,
                    ..
                } = stored
                {
                    *compiled = None;
                    *compiled_allowed = false;
                    *compiled_json = None;
                    *compiled_json_allowed = false;
                }
            }
        }
        state.entries.insert(normalize_key(&id), entry);
    }

    fn state(&self) -> RwLockReadGuard<'_, MemoryState> {
        self.state
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn state_mut(&self) -> RwLockWriteGuard<'_, MemoryState> {
        self.state
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl ModuleLoader for MemoryLoader {
    fn load(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        mark_kind_aware();
        let kind = current_import_kind();
        let relative = is_relative(specifier);
        let base = if relative {
            resolve_relative(referrer, specifier)?
        } else {
            normalize_key(specifier)
        };
        let mut state = self.state_mut();
        for candidate in key_candidates(&base) {
            if let Some(entry) = state.entries.get_mut(&candidate) {
                return Ok(Some(loaded(&candidate, entry, kind)));
            }
        }
        drop(state);
        if relative {
            Err(format!("Module not found: \"{specifier}\""))
        } else {
            Ok(None)
        }
    }

    fn on_compiled(&self, id: &str, module: &CompiledModule, has_tla: bool) {
        let mut state = self.state_mut();
        let Some(MemoryEntry::Source {
            compiled,
            compiled_allowed,
            compiled_json,
            compiled_json_allowed,
            ..
        }) = state.entries.get_mut(id)
        else {
            return;
        };
        match current_import_kind() {
            ImportKind::Js => {
                if *compiled_allowed {
                    *compiled = Some((module.clone(), has_tla));
                }
            }
            ImportKind::Json => {
                if *compiled_json_allowed {
                    *compiled_json = Some(module.clone());
                }
            }
        }
    }

    fn scope_id(&self) -> Option<String> {
        let state = self.state();
        let mut digest = Digest::new();
        digest.count(state.entries.len());
        for (id, entry) in &state.entries {
            digest.text(id);
            match entry {
                MemoryEntry::Source {
                    code, typescript, ..
                } => {
                    digest.text("source");
                    digest.bytes(&[u8::from(*typescript)]);
                    digest.text(code);
                }
                MemoryEntry::Compiled { module, has_tla } => {
                    digest.text("module");
                    digest.bytes(&[u8::from(*has_tla)]);
                    digest.text(module.name());
                    digest.bytes(&[u8::from(module.is_typescript())]);
                    digest.text(module.code());
                }
                MemoryEntry::Value { .. } => digest.text("value"),
            }
        }
        Some(digest.finish_with("memory-loader:v1"))
    }
}

/// A module's text read from directories, confined to a [`FsScope`].
///
/// A file's compilation is kept until the file's length or modification time changes, so importing the same
/// module twice compiles it once. Cloning one is cheap: every clone shares the same roots, the same scope and
/// the same cache. [`FsLoader::in_roots`] gives several ordered roots, and [`FsLoader::with_resolver`] a hook of
/// the embedder's own, without giving up that confinement or that cache.
#[derive(Clone)]
pub struct FsLoader {
    inner: Arc<FsLoaderInner>,
}

/// Turns a specifier into the candidate path an embedder's own layout names.
type PathResolver =
    dyn Fn(Option<&Path>, &str, &[PathBuf]) -> Result<Option<PathBuf>, String> + Send + Sync;

struct FsLoaderInner {
    base_dir: PathBuf,
    /// The directories specifiers are looked up in, in the order they shadow each other. [`FsLoader::new`] and
    /// [`FsLoader::in_root`] give one; [`FsLoader::in_roots`] gives the caller's.
    roots: Vec<PathBuf>,
    scope: FsScope,
    /// Whether a bare specifier is looked up in the roots instead of falling through to the host's modules.
    bare_in_roots: bool,
    /// An embedder's hook for specifiers the default rules do not describe.
    resolver: Option<Arc<PathResolver>>,
    /// What each canonical file last compiled to, keyed by its canonical path.
    cache: RwLock<HashMap<PathBuf, FsCacheEntry>>,
    /// Where each module id a run knows came from, so a relative import inside it resolves against it.
    id_to_path: RwLock<HashMap<String, PathBuf>>,
    /// Direct canonical dependency paths imported by each canonical file, so editing a transitive leaf
    /// invalidates importers whose lowered sync/async choices depend on it.
    deps_of: RwLock<HashMap<PathBuf, HashSet<PathBuf>>>,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
}

/// A file as the cache knew it, with what it compiled to as each kind of module.
struct FsCacheEntry {
    stamp: FileStamp,
    compiled: Option<(CompiledModule, bool)>,
    compiled_json: Option<CompiledModule>,
}

/// What tells a changed file from an unchanged one without reading it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

impl FsLoader {
    /// Modules read from "base_dir", with every path confined to "scope".
    pub fn new(base_dir: impl Into<PathBuf>, scope: FsScope) -> Self {
        let base_dir = base_dir.into();
        Self {
            inner: Arc::new(FsLoaderInner {
                roots: vec![base_dir.clone()],
                base_dir,
                scope,
                bare_in_roots: false,
                resolver: None,
                cache: RwLock::default(),
                id_to_path: RwLock::default(),
                deps_of: RwLock::default(),
                cache_hits: AtomicU64::new(0),
                cache_misses: AtomicU64::new(0),
            }),
        }
    }

    /// Modules read from "root", which is also the only directory they may reach.
    pub fn in_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self::new(root.clone(), FsScope::roots([root]))
    }

    /// Modules read from several ordered roots, every one of them confined by the same scope: the first is the
    /// base directory, and an earlier root shadows a later one.
    ///
    /// A relative specifier an entry program imports is looked up under each root in order; a bare specifier
    /// starts being looked up that way only once [`with_bare_in_roots`](Self::with_bare_in_roots) turns that on.
    pub fn in_roots(roots: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
        let roots: Vec<PathBuf> = roots.into_iter().map(Into::into).collect();
        let base_dir = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
        Self {
            inner: Arc::new(FsLoaderInner {
                base_dir,
                scope: FsScope::roots(roots.clone()),
                roots,
                bare_in_roots: false,
                resolver: None,
                cache: RwLock::default(),
                id_to_path: RwLock::default(),
                deps_of: RwLock::default(),
                cache_hits: AtomicU64::new(0),
                cache_misses: AtomicU64::new(0),
            }),
        }
    }

    /// The ordered roots a specifier is looked up in.
    pub fn roots(&self) -> &[PathBuf] {
        &self.inner.roots
    }

    /// Whether a bare specifier (`"lib/util.js"`) is looked up in the roots instead of falling through to the
    /// host's own modules. Off unless turned on, so a bare specifier keeps reaching host globals and aliases.
    pub fn with_bare_in_roots(self, enabled: bool) -> Self {
        self.reconfigure(move |inner| inner.bare_in_roots = enabled)
    }

    /// Installs a hook that may name the candidate path for a specifier the default rules do not describe.
    ///
    /// The hook is given the referrer's path (`None` for an entry), the specifier and the ordered roots. It
    /// answers `Ok(Some(path))` for a candidate, `Ok(None)` to fall through to the default rules, or `Err` to
    /// refuse the import. Whatever it names is still confined to the loader's scope.
    pub fn with_resolver<F>(self, resolver: F) -> Self
    where
        F: Fn(Option<&Path>, &str, &[PathBuf]) -> Result<Option<PathBuf>, String>
            + Send
            + Sync
            + 'static,
    {
        self.reconfigure(move |inner| inner.resolver = Some(Arc::new(resolver)))
    }

    /// Applies a configuration change: in place when this is the only owner of the loader, and on a fresh copy of
    /// the configuration, with an empty cache, when the loader is shared.
    fn reconfigure(self, apply: impl FnOnce(&mut FsLoaderInner)) -> Self {
        let mut loader = self;
        if let Some(inner) = Arc::get_mut(&mut loader.inner) {
            apply(inner);
            return loader;
        }
        let source = &loader.inner;
        let mut inner = FsLoaderInner {
            base_dir: source.base_dir.clone(),
            roots: source.roots.clone(),
            scope: source.scope.clone(),
            bare_in_roots: source.bare_in_roots,
            resolver: source.resolver.clone(),
            cache: RwLock::default(),
            id_to_path: RwLock::default(),
            deps_of: RwLock::default(),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
        };
        apply(&mut inner);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// How many imports a file's unchanged compilation answered.
    pub fn cache_hits(&self) -> u64 {
        self.inner.cache_hits.load(Ordering::Relaxed)
    }

    /// How many imports had to read and compile a file.
    pub fn cache_misses(&self) -> u64 {
        self.inner.cache_misses.load(Ordering::Relaxed)
    }

    /// Forgets every compilation, so the next import of each file reads it again.
    pub fn clear_cache(&self) {
        self.cache_mut().clear();
        self.deps_mut().clear();
    }

    /// The file system scope every path is confined to.
    pub fn scope(&self) -> &FsScope {
        &self.inner.scope
    }

    /// The directory relative specifiers resolve against when nothing else is known.
    pub fn base_dir(&self) -> &Path {
        &self.inner.base_dir
    }

    /// The directories a relative specifier is resolved against, in the order they are tried: the referrer's
    /// own directory, or, for a referrer the loader never handed out (the entry program), that referrer's
    /// position under each root.
    fn referrer_dirs(&self, referrer: Option<&str>) -> Vec<PathBuf> {
        let Some(referrer) = referrer else {
            return self.inner.roots.clone();
        };
        if let Some(path) = self.ids().get(referrer).cloned() {
            let dir = match path.parent() {
                Some(parent) => parent.to_path_buf(),
                None => self.inner.base_dir.clone(),
            };
            return vec![dir];
        }
        self.inner
            .roots
            .iter()
            .map(|root| {
                let path = root.join(referrer);
                match path.parent() {
                    Some(parent) => parent.to_path_buf(),
                    None => root.clone(),
                }
            })
            .collect()
    }

    /// The first candidate under "dir" that names a readable file, by its canonical path and metadata.
    fn find_in(
        &self,
        dir: &Path,
        specifier: &str,
    ) -> Result<Option<(PathBuf, std::fs::Metadata)>, String> {
        for candidate in path_candidates(specifier) {
            // A scope violation is not a missing file: the run reached for a path it may not read, and calling
            // that "not found" would hide it.
            let resolved = self
                .inner
                .scope
                .resolve_read(dir, &candidate)
                .map_err(|error| error.to_string())?;
            let meta = match std::fs::metadata(&resolved) {
                Ok(meta) => meta,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            };
            if !meta.is_file() {
                continue;
            }
            let canonical = std::fs::canonicalize(&resolved).map_err(|error| error.to_string())?;
            let Some(canonical_str) = canonical.to_str() else {
                return Err(format!(
                    "Cannot import \"{specifier}\": resolved path is not valid UTF-8"
                ));
            };
            // Defense in depth against a link that appears between the scope's check and the read: where the
            // path ends up must still be inside the scope.
            self.inner
                .scope
                .resolve_read(dir, canonical_str)
                .map_err(|error| error.to_string())?;
            return Ok(Some((canonical, meta)));
        }
        Ok(None)
    }

    /// The first candidate that names a readable file across the directories a relative specifier is tried in.
    fn find_file(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<(PathBuf, std::fs::Metadata), String> {
        for dir in self.referrer_dirs(referrer) {
            if let Some(found) = self.find_in(&dir, specifier)? {
                return Ok(found);
            }
        }
        Err(format!("Module not found: \"{specifier}\""))
    }

    /// The first candidate that names a readable file across the ordered roots.
    fn find_in_roots(
        &self,
        specifier: &str,
    ) -> Result<Option<(PathBuf, std::fs::Metadata)>, String> {
        for root in &self.inner.roots {
            if let Some(found) = self.find_in(root, specifier)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Confines and checks a candidate a resolver named, so a custom specifier reaches no further than a default
    /// one: the scope refuses `..`, an absolute path outside the roots and a link that leads out of them.
    fn resolve_confined_file(
        &self,
        cwd: &Path,
        candidate: &Path,
        specifier: &str,
    ) -> Result<(PathBuf, std::fs::Metadata), String> {
        let Some(candidate_str) = candidate.to_str() else {
            return Err(format!(
                "Cannot import \"{specifier}\": resolved path is not valid UTF-8"
            ));
        };
        let resolved = self
            .inner
            .scope
            .resolve_read(cwd, candidate_str)
            .map_err(|error| error.to_string())?;
        let meta = match std::fs::metadata(&resolved) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(format!("Module not found: \"{specifier}\""));
            }
            Err(error) => return Err(error.to_string()),
        };
        if !meta.is_file() {
            return Err(format!("Module not found: \"{specifier}\""));
        }
        let canonical = std::fs::canonicalize(&resolved).map_err(|error| error.to_string())?;
        let Some(canonical_str) = canonical.to_str() else {
            return Err(format!(
                "Cannot import \"{specifier}\": resolved path is not valid UTF-8"
            ));
        };
        self.inner
            .scope
            .resolve_read(cwd, canonical_str)
            .map_err(|error| error.to_string())?;
        Ok((canonical, meta))
    }

    /// The id a run knows a file by: its path relative to the base directory when it is under it, and its
    /// canonical path otherwise.
    fn id_of(&self, path: &Path) -> String {
        match path.strip_prefix(self.canonical_base()) {
            Ok(relative) => {
                let text = relative.to_string_lossy();
                #[cfg(windows)]
                {
                    text.replace('\\', "/")
                }
                #[cfg(not(windows))]
                {
                    text.into_owned()
                }
            }
            Err(_) => path.to_string_lossy().into_owned(),
        }
    }

    fn deps(&self) -> RwLockReadGuard<'_, HashMap<PathBuf, HashSet<PathBuf>>> {
        self.inner
            .deps_of
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn deps_mut(&self) -> RwLockWriteGuard<'_, HashMap<PathBuf, HashSet<PathBuf>>> {
        self.inner
            .deps_of
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Checks that every recorded transitive dependency still matches its cached stamp on disk.
    fn deps_unchanged(&self, root: &Path) -> bool {
        let deps_snapshot: HashMap<PathBuf, Vec<PathBuf>> = {
            let deps = self.deps();
            if !deps.contains_key(root) {
                return true;
            }
            deps.iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect()
        };
        let mut visited = HashSet::new();
        visited.insert(root.to_path_buf());
        let mut stack = deps_snapshot.get(root).cloned().unwrap_or_default();
        while let Some(dep) = stack.pop() {
            if !visited.insert(dep.clone()) {
                continue;
            }
            let expected = {
                let cache = self.cache();
                cache.get(&dep).map(|entry| entry.stamp)
            };
            let Some(expected) = expected else {
                return false;
            };
            let Ok(meta) = std::fs::metadata(&dep) else {
                return false;
            };
            if FileStamp::of(&meta) != expected {
                return false;
            }
            if let Some(children) = deps_snapshot.get(&dep) {
                stack.extend(children.iter().cloned());
            }
        }
        true
    }

    /// The base directory as a path a canonical file can be compared with.
    fn canonical_base(&self) -> PathBuf {
        canonicalize_loose(&self.inner.base_dir).unwrap_or_else(|| normalize(&self.inner.base_dir))
    }

    fn cache(&self) -> RwLockReadGuard<'_, HashMap<PathBuf, FsCacheEntry>> {
        self.inner
            .cache
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn cache_mut(&self) -> RwLockWriteGuard<'_, HashMap<PathBuf, FsCacheEntry>> {
        self.inner
            .cache
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn ids(&self) -> RwLockReadGuard<'_, HashMap<String, PathBuf>> {
        self.inner
            .id_to_path
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn ids_mut(&self) -> RwLockWriteGuard<'_, HashMap<String, PathBuf>> {
        self.inner
            .id_to_path
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Takes a file the resolution settled on through the id it is known by, its dependency record, the cache
    /// and, when nothing unchanged answers it, the read that starts a compilation.
    fn load_at(
        &self,
        referrer: Option<&str>,
        canonical_path: PathBuf,
        meta: std::fs::Metadata,
    ) -> Result<LoadedModule, String> {
        let id = self.id_of(&canonical_path);
        if let Some(ref_id) = referrer
            && let Some(ref_path) = self.ids().get(ref_id).cloned()
        {
            self.deps_mut()
                .entry(ref_path)
                .or_default()
                .insert(canonical_path.clone());
        }
        self.ids_mut().insert(id.clone(), canonical_path.clone());
        let pre_stamp = FileStamp::of(&meta);
        let kind = current_import_kind();
        match kind {
            ImportKind::Json => {
                let cached = match self.cache().get(&canonical_path) {
                    Some(entry) if entry.stamp == pre_stamp => entry.compiled_json.clone(),
                    _ => None,
                };
                if let Some(module) = cached {
                    self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
                    mark_cached_json();
                    return Ok(LoadedModule::Compiled {
                        id,
                        module,
                        has_tla: false,
                    });
                }
            }
            ImportKind::Js => {
                let cached = match self.cache().get(&canonical_path) {
                    Some(entry) if entry.stamp == pre_stamp => entry
                        .compiled
                        .as_ref()
                        .map(|(module, has_tla)| (module.clone(), *has_tla)),
                    _ => None,
                };
                if let Some((module, has_tla)) = cached
                    && self.deps_unchanged(&canonical_path)
                {
                    self.inner.cache_hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(LoadedModule::Compiled {
                        id,
                        module,
                        has_tla,
                    });
                }
            }
        }
        self.inner.cache_misses.fetch_add(1, Ordering::Relaxed);
        let code = std::fs::read_to_string(&canonical_path).map_err(|error| error.to_string())?;
        let post_stamp = std::fs::metadata(&canonical_path)
            .ok()
            .map(|meta| FileStamp::of(&meta));
        {
            let mut cache = self.cache_mut();
            if post_stamp == Some(pre_stamp) {
                // A compilation of another kind for these same bytes stays: only the kind that missed is cleared.
                if let Some(entry) = cache.get_mut(&canonical_path)
                    && entry.stamp == pre_stamp
                {
                    match kind {
                        ImportKind::Json => entry.compiled_json = None,
                        ImportKind::Js => entry.compiled = None,
                    }
                } else {
                    cache.insert(
                        canonical_path.clone(),
                        FsCacheEntry {
                            stamp: pre_stamp,
                            compiled: None,
                            compiled_json: None,
                        },
                    );
                }
            } else {
                // File changed while reading: do not cache these bytes under either stamp.
                cache.remove(&canonical_path);
            }
        }
        let typescript = matches!(
            canonical_path
                .extension()
                .and_then(|extension| extension.to_str()),
            Some("ts" | "mts")
        );
        Ok(LoadedModule::Source {
            id,
            code,
            typescript,
        })
    }
}

impl ModuleLoader for FsLoader {
    fn load(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        mark_kind_aware();
        if specifier.contains('\0') {
            return Err(format!(
                "Cannot import \"{specifier}\": the path contains a NUL byte"
            ));
        }
        if specifier.starts_with("file:") {
            return Err(format!(
                "Cannot import \"{specifier}\": file: URLs are not allowed"
            ));
        }
        if let Some(resolver) = &self.inner.resolver {
            let referrer_path = referrer.map(|referrer| {
                self.ids()
                    .get(referrer)
                    .cloned()
                    .unwrap_or_else(|| self.inner.base_dir.join(referrer))
            });
            let cwd = referrer_path
                .as_deref()
                .and_then(Path::parent)
                .unwrap_or(&self.inner.base_dir);
            if let Some(candidate) =
                resolver(referrer_path.as_deref(), specifier, &self.inner.roots)?
            {
                let (canonical_path, meta) =
                    self.resolve_confined_file(cwd, &candidate, specifier)?;
                return self.load_at(referrer, canonical_path, meta).map(Some);
            }
        }
        if is_bare(specifier) {
            // A built-in namespace is never a file, however the roots are named.
            if specifier.starts_with("std:") || specifier.starts_with("node:") {
                return Ok(None);
            }
            if !self.inner.bare_in_roots {
                return Ok(None);
            }
            return match self.find_in_roots(specifier)? {
                Some((canonical_path, meta)) => {
                    self.load_at(referrer, canonical_path, meta).map(Some)
                }
                None => Ok(None),
            };
        }
        let (canonical_path, meta) = self.find_file(referrer, specifier)?;
        self.load_at(referrer, canonical_path, meta).map(Some)
    }

    fn on_compiled(&self, id: &str, module: &CompiledModule, has_tla: bool) {
        let Some(path) = self.ids().get(id).cloned() else {
            return;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            return;
        };
        let current_stamp = FileStamp::of(&meta);
        let mut cache = self.cache_mut();
        if let Some(entry) = cache.get_mut(&path)
            && entry.stamp == current_stamp
        {
            // Store only when the file on disk still matches the stamp recorded for the bytes that compiled.
            match current_import_kind() {
                ImportKind::Js => entry.compiled = Some((module.clone(), has_tla)),
                ImportKind::Json => entry.compiled_json = Some(module.clone()),
            }
        }
    }

    fn scope_id(&self) -> Option<String> {
        let mut digest = Digest::new();
        match &self.inner.scope {
            FsScope::Unrestricted => digest.text("fs:unrestricted"),
            FsScope::Roots(roots) => {
                digest.text("fs:roots");
                let mut roots: Vec<String> = roots
                    .iter()
                    .map(|root| {
                        canonicalize_loose(root)
                            .unwrap_or_else(|| normalize(root))
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                roots.sort();
                digest.count(roots.len());
                for root in &roots {
                    digest.text(root);
                }
            }
        }
        digest.text(&self.canonical_base().to_string_lossy());
        // More than the base directory, a bare specifier that resolves in the roots and a custom resolver each
        // change what a loader answers, so each is part of its identity. A loader of the default shape hashes
        // exactly as it did before they existed, so its snapshots still resume.
        if self.inner.bare_in_roots
            || self.inner.resolver.is_some()
            || self.inner.roots.len() != 1
            || self.inner.roots.first() != Some(&self.inner.base_dir)
        {
            digest.text("fs-loader:configuration");
            digest.count(self.inner.roots.len());
            for root in &self.inner.roots {
                let canonical = canonicalize_loose(root).unwrap_or_else(|| normalize(root));
                digest.text(&canonical.to_string_lossy());
            }
            digest.bytes(&[
                u8::from(self.inner.bare_in_roots),
                u8::from(self.inner.resolver.is_some()),
            ]);
        }
        Some(digest.finish_with("fs-loader:v1"))
    }
}

/// A module entry as the loader hands it to a run: its text, its compiled form or its value, as it was stored,
/// and as the kind of import it was asked for.
fn loaded(id: &str, entry: &mut MemoryEntry, kind: ImportKind) -> LoadedModule {
    match entry {
        MemoryEntry::Source {
            code,
            typescript,
            compiled,
            compiled_allowed,
            compiled_json,
            compiled_json_allowed,
        } => match kind {
            ImportKind::Js => {
                if compiled.is_none() {
                    *compiled_allowed = true;
                }
                match compiled {
                    Some((module, has_tla)) => LoadedModule::Compiled {
                        id: id.to_owned(),
                        module: module.clone(),
                        has_tla: *has_tla,
                    },
                    None => LoadedModule::Source {
                        id: id.to_owned(),
                        code: code.clone(),
                        typescript: *typescript,
                    },
                }
            }
            ImportKind::Json => match compiled_json {
                Some(module) => {
                    mark_cached_json();
                    LoadedModule::Compiled {
                        id: id.to_owned(),
                        module: module.clone(),
                        has_tla: false,
                    }
                }
                None => {
                    *compiled_json_allowed = true;
                    LoadedModule::Source {
                        id: id.to_owned(),
                        code: code.clone(),
                        typescript: *typescript,
                    }
                }
            },
        },
        MemoryEntry::Compiled { module, has_tla } => LoadedModule::Compiled {
            id: id.to_owned(),
            module: module.clone(),
            has_tla: *has_tla,
        },
        MemoryEntry::Value { value } => LoadedModule::Value {
            id: id.to_owned(),
            value: value.clone(),
        },
    }
}

/// The key a memory module is stored and found under: forward slashes, and no leading `./`.
fn normalize_key(id: &str) -> String {
    let id = id.replace('\\', "/");
    match id.strip_prefix("./") {
        Some(rest) => rest.to_owned(),
        None => id,
    }
}

/// Whether a specifier is written relative to the module that imports it.
fn is_relative(specifier: &str) -> bool {
    matches!(specifier, "." | "..") || specifier.starts_with("./") || specifier.starts_with("../")
}

/// Whether a specifier names a package or an alias rather than a path: the loader leaves those to the runtime.
fn is_bare(specifier: &str) -> bool {
    !specifier.starts_with('.')
        && !specifier.starts_with('/')
        && !specifier.starts_with('\\')
        && !Path::new(specifier).is_absolute()
}

/// The keys a memory specifier may name, in the order they are tried.
fn key_candidates(base: &str) -> [String; 6] {
    [
        base.to_owned(),
        format!("{base}.js"),
        format!("{base}.mjs"),
        format!("{base}.ts"),
        format!("{base}/index.js"),
        format!("{base}/index.ts"),
    ]
}

/// The paths a file specifier may name, in the order they are tried.
fn path_candidates(specifier: &str) -> Vec<String> {
    let mut candidates = vec![specifier.to_owned()];
    if !has_known_extension(specifier) {
        for extension in [".js", ".mjs", ".ts"] {
            candidates.push(format!("{specifier}{extension}"));
        }
        candidates.push(format!("{specifier}/index.js"));
        candidates.push(format!("{specifier}/index.ts"));
    }
    candidates
}

/// Whether a specifier already ends in an extension a module is written in, so appending another would be
/// nonsense.
fn has_known_extension(specifier: &str) -> bool {
    matches!(
        Path::new(specifier)
            .extension()
            .and_then(|extension| extension.to_str()),
        Some("js" | "mjs" | "ts" | "mts" | "json")
    )
}

/// Resolves a relative specifier against the directory of "referrer", lexically: no file system is touched, and
/// a `..` above the root of the memory tree is refused.
fn resolve_relative(referrer: Option<&str>, specifier: &str) -> Result<String, String> {
    let reference = referrer.map(normalize_key);
    let mut segments: Vec<String> = reference
        .as_deref()
        .and_then(|key| key.rsplit_once('/'))
        .map(|(dir, _)| {
            dir.split('/')
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    for segment in specifier.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(format!(
                        "Cannot resolve \"{specifier}\": escapes module root"
                    ));
                }
            }
            other => segments.push(other.to_owned()),
        }
    }
    Ok(segments.join("/"))
}
