//! Host extensions: composable units of host capabilities that a `Runtime` installs once and every run gets.
//!
//! An extension contributes host globals, module specifier aliases and precompiled boot modules (a `std.js`).
//! Boot modules run synchronously, once per runtime, and the VM state they leave behind is cached in a
//! [`BootImage`] that each later run clones, so the cost of interpreting the standard library is paid once.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::accessors::Read;
use crate::bytecode::{FuncProto, ModuleSource, TemplateSite};
use crate::object::{Atom, Obj, SYM_LAST};
use crate::strings::{StrId, Strings};
use crate::value::{Id, Slot, Value};
use crate::vm::{Names, Realm, Vm};
use crate::{CompiledModule, Diagnostic, DiagnosticKind, HostValue, Limits, Run};

/// A composable unit of host capabilities registered on a [`Runtime`](crate::Runtime) via
/// [`Runtime::extension`](crate::Runtime::extension).
pub trait Extension: Send + Sync {
    /// Host globals contributed for each run (and on resume).
    fn globals(&self, _run: &Run) -> Vec<(String, HostValue)> {
        Vec::new()
    }

    /// Module specifier aliases mapped to global names, e.g. `("std:fs", "fs")`.
    fn modules(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Precompiled JS modules installed before user code runs (e.g. `std.js`).
    ///
    /// Each boot module runs synchronously once per [`Runtime`](crate::Runtime) with no per-run
    /// host globals installed yet, and the resulting VM state is cached. If a boot module returns
    /// an object, its own enumerable string properties are bound as globals visible to subsequent
    /// boot modules and user code. Functions and methods exported by boot modules may reference
    /// host globals lazily at call time; those slots are bound when each run starts or resumes.
    fn boot_modules(&self) -> Vec<CompiledModule> {
        Vec::new()
    }

    /// Optional canonical capability scope digest folded into snapshot `hosts_id`.
    fn scope_id(&self) -> Option<String> {
        None
    }
}

/// The VM state a run of the boot modules left behind, cached once per runtime and cloned into every run's heap.
pub(crate) struct BootImage {
    pub atoms: Strings,
    pub heap_objs: Vec<Obj>,
    pub heap_weak: bool,
    pub cells: Vec<Slot>,
    pub realm: Realm,
    pub names: Names,
    pub global_map: FxHashMap<Atom, Value>,
    pub char_strs: Vec<StrId>,
    pub protos: Vec<Arc<FuncProto>>,
    pub consts: Vec<Value>,
    pub templates: Vec<TemplateSite>,
    pub template_objs: Vec<Option<Id>>,
    pub globals: Vec<Value>,
    pub global_names: Vec<Atom>,
    pub loaded_sources: Vec<Arc<ModuleSource>>,
    pub bigints: crate::builtins::bigint::Interned,
    pub arrays_walked: bool,
    pub digest: String,
}

/// `BootImage` is shared between a runtime's threads, exactly as the fresh runtime's own image is (`Heap` already
/// lives in a `static`).
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BootImage>();
};

/// A deterministic 16-hex FNV-1a digest of the boot modules, for snapshot `hosts_id` folding and cache keys.
pub(crate) fn boot_modules_digest(modules: &[CompiledModule]) -> String {
    fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h
    }
    let mut h = 0xcbf2_9ce4_8422_2325;
    h = fnv(h, &(modules.len() as u64).to_le_bytes());
    for m in modules {
        let name = m.name();
        h = fnv(h, &(name.len() as u64).to_le_bytes());
        h = fnv(h, name.as_bytes());
        let code = m.code();
        h = fnv(h, &(code.len() as u64).to_le_bytes());
        h = fnv(h, code.as_bytes());
        h = fnv(h, crate::snapshot::bytecode_hash(m.parts().0).as_bytes());
        // Only TypeScript modules fold this in, so JavaScript-only boot digests stay as they were.
        if m.is_typescript() {
            h = fnv(h, b"ts");
        }
    }
    format!("{h:016x}")
}

impl BootImage {
    /// Runs `modules` synchronously in a fresh VM and caches the state they leave behind.
    pub(crate) fn build(modules: &[CompiledModule]) -> Result<Arc<BootImage>, Diagnostic> {
        let mut vm = Vm::new(
            crate::host::RunHost::bare(),
            Limits::default(),
            Strings::fresh(),
        );
        vm.setup();
        // Prevent incremental GC from running mid-boot so the cached boot heap is dense and idle.
        vm.gc.obj_limit = usize::MAX;
        vm.gc.cell_limit = usize::MAX;
        // Deep JS in a boot module needs a valid stack guard, as a run's own driver sets up.
        let probe = 0u8;
        vm.stack_base = &probe as *const u8 as usize;
        vm.stack_budget = crate::run::RUN_STACK_BUDGET;

        for module in modules {
            let entry_idx = match vm.load_module(module) {
                Ok(idx) => idx,
                Err(e) => {
                    if let Some((kind, message)) = vm.fatal.take() {
                        return Err(crate::run::diagnostic(kind, message));
                    }
                    return Err(crate::run::diagnose(&mut vm, &e, ""));
                }
            };
            let entry = module_entry(&mut vm, entry_idx);
            let result = match vm.call(&entry, Value::Undef, &[]) {
                Ok(v) => v,
                Err(e) => {
                    if let Some((kind, message)) = vm.fatal.take() {
                        return Err(crate::run::diagnostic(kind, message));
                    }
                    return Err(crate::run::diagnose(&mut vm, &e, ""));
                }
            };
            if let Some((kind, message)) = vm.fatal.take() {
                return Err(crate::run::diagnostic(kind, message));
            }
            // A boot module that returns an object binds its own enumerable string properties as globals.
            if let Value::Obj(id) = result {
                install_exports(&mut vm, id)?;
            }
        }
        if let Some((kind, message)) = vm.fatal.take() {
            return Err(crate::run::diagnostic(kind, message));
        }
        if !vm.jobs.is_empty() {
            return Err(Diagnostic {
                kind: DiagnosticKind::ExecutionFailure,
                message: "Boot module left pending microtask jobs.".into(),
                location: None,
                suggestions: Vec::new(),
            });
        }

        let heap_objs = vm.heap.flatten_for_boot().map_err(|msg| Diagnostic {
            kind: DiagnosticKind::ExecutionFailure,
            message: msg.into(),
            location: None,
            suggestions: Vec::new(),
        })?;
        let heap_weak = vm.heap.weak;
        let loaded_sources = vm.loaded_code.take().map(|s| s.sources).unwrap_or_default();
        Ok(Arc::new(BootImage {
            atoms: std::mem::replace(&mut vm.atoms, Strings::new()),
            heap_objs,
            heap_weak,
            cells: std::mem::take(&mut vm.cells),
            realm: std::mem::take(&mut vm.realm),
            names: vm.names.clone(),
            global_map: std::mem::take(&mut vm.global_map),
            char_strs: std::mem::take(&mut vm.char_strs),
            protos: std::mem::take(&mut vm.protos),
            consts: std::mem::take(&mut vm.consts),
            templates: vm.templates_ref().to_vec(),
            template_objs: vm.template_objs_ref().clone(),
            globals: std::mem::take(&mut vm.globals),
            global_names: std::mem::take(&mut vm.global_names),
            loaded_sources,
            bigints: std::mem::take(&mut vm.bigints),
            arrays_walked: vm.arrays_walked,
            digest: boot_modules_digest(modules),
        }))
    }
}

/// The entry closure of a loaded module's program, as `session::make_module_entry` builds it.
fn module_entry(vm: &mut Vm, entry_idx: usize) -> Value {
    let proto = vm.protos[entry_idx].clone();
    let fp = vm.realm.function_proto;
    Value::Obj(vm.alloc(Obj::new(
        Some(fp),
        crate::object::Kind::Closure(Box::new(crate::object::Closure {
            proto,
            upvals: Arc::from(Vec::new()),
            this: Value::Undef,
            home: Value::Undef,
            fields: Value::Undef,
        })),
    )))
}

/// Binds `id`'s own enumerable string properties as globals, updating the global slots already made for them.
fn install_exports(vm: &mut Vm, id: Id) -> Result<(), Diagnostic> {
    let target = Value::Obj(id);
    for key in vm.own_keys(id) {
        if key <= SYM_LAST {
            continue;
        }
        if !vm.own_slot(id, key).is_some_and(|slot| slot.enumerable) {
            continue;
        }
        let value = match vm.op_read(&target, key) {
            Ok(Read::Value(v)) => v,
            Ok(Read::Getter(g)) => match vm.call(&g, target, &[]) {
                Ok(v) => v,
                Err(e) => return Err(crate::run::diagnose(vm, &e, "")),
            },
            Err(e) => return Err(crate::run::diagnose(vm, &e, "")),
        };
        vm.global_map.insert(key, value);
        for (slot, &name) in vm.globals.iter_mut().zip(vm.global_names.iter()) {
            if name == key {
                *slot = value;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(code: &str, name: &str) -> CompiledModule {
        crate::run::compile_module(code, name, false, 0, 1 << 20).unwrap()
    }

    #[test]
    fn boot_modules_run_and_their_exports_become_globals() {
        let m = module("const hidden = 7; ({ a: 1, b: 'hi' });", "std.js");
        let img = BootImage::build(&[m]).unwrap();
        assert_eq!(img.digest.len(), 16);
        assert!(!img.heap_objs.is_empty());
        let a = img.atoms.lookup("a").expect("export bound as a global");
        assert!(matches!(img.global_map.get(&a), Some(Value::Num(n)) if *n == 1.0));
        let b = img.atoms.lookup("b").expect("export bound as a global");
        assert!(matches!(img.global_map.get(&b), Some(Value::Str(_))));
        // A hidden top-level binding is not exported.
        assert!(
            img.atoms
                .lookup("hidden")
                .is_none_or(|k| !img.global_map.contains_key(&k))
        );

        // The cached heap clones cleanly into independent runs.
        let one = crate::collector::Heap::from_boot(&img.heap_objs, img.heap_weak).unwrap();
        let two = crate::collector::Heap::from_boot(&img.heap_objs, img.heap_weak).unwrap();
        assert_eq!(one.len(), img.heap_objs.len());
        assert_eq!(two.len(), one.len());
    }

    #[test]
    fn a_boot_module_error_is_a_diagnostic() {
        let m = module("throw new RangeError('nope');", "std.js");
        let err = match BootImage::build(&[m]) {
            Ok(_) => panic!("expected a diagnostic"),
            Err(e) => e,
        };
        assert!(err.message.to_string_lossy().contains("nope"));
    }

    #[test]
    fn the_digest_is_deterministic_and_order_sensitive() {
        let a = module("1 + 1;", "a.js");
        let b = module("2 + 2;", "b.js");
        assert_eq!(
            boot_modules_digest(std::slice::from_ref(&a)),
            boot_modules_digest(std::slice::from_ref(&a))
        );
        assert_ne!(
            boot_modules_digest(std::slice::from_ref(&a)),
            boot_modules_digest(std::slice::from_ref(&b))
        );
        assert_ne!(
            boot_modules_digest(&[a.clone(), b.clone()]),
            boot_modules_digest(&[b, a])
        );
    }
}
