//! Single-thread live sessions ([`LiveSession`]): a live VM entered directly from Rust closures
//! with zero JS trampoline overhead, GC-tracked pinned [`Root`] handles, GC-reclaimed single-thread
//! closures ([`HostCtx::local_fn`]), and typed thread-local host state ([`LiveSession::set_data`] /
//! [`HostCtx::with_data`]).
//!
//! Unlike the durable, `Send` [`Session`](crate::Session), a `LiveSession` is `!Send + !Sync` and
//! cannot be snapshotted. Its non-`Send` closures and host data live in a thread-local table keyed
//! by a unique non-zero `live_id`, keeping [`Vm`] itself `Send` and adding zero overhead to normal
//! [`Runtime::execute`](crate::Runtime::execute) or durable [`Session`](crate::Session) runs.

use std::any::{Any, TypeId};
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

use crate::host::{Callee, FnEntry};
use crate::program::Program;
use crate::time::Instant;
use crate::value::{Id, Value};
use crate::vm::Vm;
use crate::{
    Args, Code, CompiledModule, Diagnostic, HostCtx, Limits, Outcome, ProgramOptions, Runtime, Val,
};

static NEXT_LIVE_ID: AtomicU64 = AtomicU64::new(1);

fn next_live_id() -> u64 {
    loop {
        let id = NEXT_LIVE_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

#[inline]
fn next_gen(g: u32) -> u32 {
    let n = g.wrapping_add(1);
    if n == 0 { 1 } else { n }
}

// ---------- thread-local store for non-Send closures & typed data ----------

pub(crate) type LocalFn =
    dyn for<'a> Fn(&mut HostCtx<'a>, Args<'a>) -> Result<Val<'a>, Val<'a>> + 'static;

struct LocalFnSlot {
    /// Generation of this slot (starts at 1, skips 0 on wrap).
    generation: u32,
    func: Option<Rc<LocalFn>>,
}

#[derive(Default)]
struct LiveStore {
    fns: Vec<LocalFnSlot>,
    fn_free: Vec<u32>,
    data: FxHashMap<TypeId, Box<dyn Any>>,
}

#[derive(Default)]
struct LiveStores {
    /// 1-entry cache for the most recently accessed `LiveSession` on this thread.
    last: Option<(u64, Rc<RefCell<LiveStore>>)>,
    map: FxHashMap<u64, Rc<RefCell<LiveStore>>>,
}

thread_local! {
    static LIVE_STORES: RefCell<LiveStores> = RefCell::new(LiveStores::default());
}

fn register_live_store(live_id: u64) {
    let store = Rc::new(RefCell::new(LiveStore::default()));
    let prev = LIVE_STORES
        .try_with(|cell| {
            let mut stores = cell.borrow_mut();
            stores.map.insert(live_id, store.clone());
            stores.last.replace((live_id, store))
        })
        .ok()
        .flatten();
    drop(prev);
}

fn unregister_live_store(live_id: u64) {
    let removed = LIVE_STORES
        .try_with(|cell| {
            let mut stores = cell.borrow_mut();
            let cached = stores
                .last
                .take_if(|(id, _)| *id == live_id)
                .map(|(_, s)| s);
            let from_map = stores.map.remove(&live_id);
            (cached, from_map)
        })
        .ok();
    // Drop the store (and all captured closures / typed host data) OUTSIDE the TLS RefCell borrow.
    drop(removed);
}

fn get_live_store(live_id: u64) -> Option<Rc<RefCell<LiveStore>>> {
    let (found, prev) = LIVE_STORES
        .try_with(|cell| {
            {
                let stores = cell.borrow();
                if let Some((cached_id, store)) = &stores.last
                    && *cached_id == live_id
                {
                    return (Some(store.clone()), None);
                }
            }
            let mut stores = cell.borrow_mut();
            let store = stores.map.get(&live_id).cloned();
            let prev = store
                .as_ref()
                .and_then(|s| stores.last.replace((live_id, s.clone())));
            (store, prev)
        })
        .ok()?;
    drop(prev);
    found
}

fn insert_local_fn(live_id: u64, func: Rc<LocalFn>) -> Option<(u32, u32)> {
    let store = get_live_store(live_id)?;
    let mut s = store.borrow_mut();
    if let Some(slot) = s.fn_free.pop() {
        let entry = &mut s.fns[slot as usize];
        entry.func = Some(func);
        return Some((slot, entry.generation));
    }
    let slot = u32::try_from(s.fns.len()).ok()?;
    s.fns.push(LocalFnSlot {
        generation: 1,
        func: Some(func),
    });
    Some((slot, 1))
}

fn lookup_local_fn(live_id: u64, slot: u32, generation: u32) -> Option<Rc<LocalFn>> {
    if generation == 0 {
        return None;
    }
    let (found, prev) = LIVE_STORES
        .try_with(|cell| {
            // Fast path: 1-entry cache hit without hashing or cloning the store Rc.
            {
                let stores = cell.borrow();
                if let Some((cached_id, store)) = &stores.last
                    && *cached_id == live_id
                {
                    let s = store.borrow();
                    let func = s
                        .fns
                        .get(slot as usize)
                        .filter(|e| e.generation == generation)
                        .and_then(|e| e.func.clone());
                    return (func, None);
                }
            }
            let mut stores = cell.borrow_mut();
            let Some(store) = stores.map.get(&live_id).cloned() else {
                return (None, None);
            };
            let func = {
                let s = store.borrow();
                s.fns
                    .get(slot as usize)
                    .filter(|e| e.generation == generation)
                    .and_then(|e| e.func.clone())
            };
            let prev = stores.last.replace((live_id, store));
            (func, prev)
        })
        .ok()?;
    drop(prev);
    found
}

/// Releases reclaimed local closures from `LIVE_STORES` after GC sweeps their JS function objects.
/// Drops all freed `Rc<LocalFn>` values outside every `RefCell` borrow.
pub(crate) fn reclaim_local_fns(reclaimed: &[(u64, u32, u32)]) {
    if reclaimed.is_empty() {
        return;
    }
    let mut to_drop: Vec<Rc<LocalFn>> = Vec::with_capacity(reclaimed.len());
    for &(live_id, slot, generation) in reclaimed {
        let Some(store) = get_live_store(live_id) else {
            continue;
        };
        let mut s = store.borrow_mut();
        if let Some(entry) = s.fns.get_mut(slot as usize)
            && entry.generation == generation
            && let Some(func) = entry.func.take()
        {
            entry.generation = next_gen(entry.generation);
            s.fn_free.push(slot);
            to_drop.push(func);
        }
    }
    // Dropped outside all RefCell borrows so Drop impls may safely re-enter `LIVE_STORES`.
    drop(to_drop);
}

/// Invokes a single-thread `local_fn` registered in `LIVE_STORES`.
pub(crate) fn call_local(
    vm: &mut Vm,
    live_id: u64,
    slot: u32,
    generation: u32,
    this: Value,
    args: &[Value],
    label: Option<String>,
) -> crate::vm::Res {
    if !vm.live.as_deref().is_some_and(|l| l.live_id == live_id) {
        return Err(vm.type_error("Local host function does not belong to this LiveSession."));
    }
    let Some(func) = lookup_local_fn(live_id, slot, generation) else {
        return Err(vm.type_error("Local host function has been reclaimed."));
    };
    let watched = label.is_some();
    if let Some(label) = label {
        let call = vm.host.next_call();
        vm.host.enter_sync(call, label);
    }
    let span = vm.host_span();
    let mut ctx = HostCtx::new(vm, span);
    let r = (func)(&mut ctx, Args::new(this, args));
    let (vm, span) = ctx.into_parts();
    vm.end_host_span(span);
    if watched {
        vm.host.leave_sync();
    }
    r.map(|v| v.v).map_err(|e| e.v)
}

fn store_set_data<T: 'static>(live_id: u64, val: T) {
    let Some(store) = get_live_store(live_id) else {
        return;
    };
    let old = store
        .borrow_mut()
        .data
        .insert(TypeId::of::<T>(), Box::new(val));
    // Drop any previous value outside the RefCell borrow.
    drop(old);
}

fn store_with_data<T: 'static, R>(live_id: u64, f: impl FnOnce(&T) -> R) -> Option<R> {
    let store = get_live_store(live_id)?;
    let borrow = store.borrow();
    let any = borrow.data.get(&TypeId::of::<T>())?;
    let val = any.downcast_ref::<T>()?;
    Some(f(val))
}

fn store_with_data_mut<T: 'static, R>(live_id: u64, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    let store = get_live_store(live_id)?;
    let mut borrow = store.borrow_mut();
    let any = borrow.data.get_mut(&TypeId::of::<T>())?;
    let val = any.downcast_mut::<T>()?;
    Some(f(val))
}

/// Heap bytes owned by the thread-local `LiveStore` for `live_id` (local closures and typed data).
pub(crate) fn live_store_bytes(live_id: u64) -> usize {
    LIVE_STORES
        .try_with(|cell| {
            let Ok(stores) = cell.try_borrow() else {
                return 0;
            };
            let store = stores
                .last
                .as_ref()
                .filter(|(id, _)| *id == live_id)
                .map(|(_, s)| s)
                .or_else(|| stores.map.get(&live_id));
            let Some(store) = store else {
                return 0;
            };
            let Ok(s) = store.try_borrow() else {
                return 0;
            };
            let mut bytes = crate::mem_stats::arc_overhead()
                .saturating_add(std::mem::size_of::<RefCell<LiveStore>>())
                .saturating_add(crate::mem_stats::vec_bytes(&s.fns))
                .saturating_add(crate::mem_stats::vec_bytes(&s.fn_free))
                .saturating_add(
                    crate::mem_stats::hash_table_bytes::<(TypeId, Box<dyn Any>)>(s.data.capacity()),
                );
            for slot in &s.fns {
                if let Some(func) = &slot.func {
                    bytes = bytes
                        .saturating_add(crate::mem_stats::arc_overhead())
                        .saturating_add(std::mem::size_of_val(&**func));
                }
            }
            for val in s.data.values() {
                bytes = bytes.saturating_add(std::mem::size_of_val(&**val));
            }
            bytes
        })
        .unwrap_or(0)
}

// ---------- VM-side cold tables (Send, boxed on Vm) ----------

/// A pinned handle to a JavaScript value held by a [`LiveSession`].
///
/// The referenced value stays alive across garbage collection cycles until unpinned via
/// [`LiveSession::unroot`] or [`HostCtx::unroot`]. Stale roots and roots from another session
/// safely resolve to `None` in [`HostCtx::get_root`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Root {
    live_id: u64,
    slot: u32,
    generation: u32,
}

struct RootSlot {
    /// Non-zero generation of this slot (starts at 1, skips 0 on wrap).
    generation: u32,
    val: Option<Value>,
}

/// Cold per-`LiveSession` root table stored in `Vm::live: Option<Box<LiveRoots>>`.
/// Remains `Send` so `Vm: Send` is preserved.
pub(crate) struct LiveRoots {
    pub(crate) live_id: u64,
    pinned: Vec<RootSlot>,
    free: Vec<u32>,
    /// Free indices in `vm.host.functions` reclaimed from GC-swept `local_fn` objects.
    pub(crate) fn_free: Vec<usize>,
}

impl LiveRoots {
    pub(crate) fn new() -> Self {
        let live_id = next_live_id();
        register_live_store(live_id);
        Self {
            live_id,
            pinned: Vec::new(),
            free: Vec::new(),
            fn_free: Vec::new(),
        }
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &Value> {
        self.pinned.iter().filter_map(|s| s.val.as_ref())
    }

    fn insert(&mut self, v: Value) -> Option<Root> {
        if let Some(slot) = self.free.pop() {
            let entry = &mut self.pinned[slot as usize];
            entry.val = Some(v);
            return Some(Root {
                live_id: self.live_id,
                slot,
                generation: entry.generation,
            });
        }
        let slot = u32::try_from(self.pinned.len()).ok()?;
        self.pinned.push(RootSlot {
            generation: 1,
            val: Some(v),
        });
        Some(Root {
            live_id: self.live_id,
            slot,
            generation: 1,
        })
    }

    fn get(&self, root: Root) -> Option<Value> {
        if root.live_id != self.live_id || root.generation == 0 {
            return None;
        }
        let entry = self.pinned.get(root.slot as usize)?;
        if entry.generation != root.generation {
            return None;
        }
        entry.val
    }

    fn remove(&mut self, root: Root) {
        if root.live_id != self.live_id || root.generation == 0 {
            return;
        }
        let Some(entry) = self.pinned.get_mut(root.slot as usize) else {
            return;
        };
        if entry.generation == root.generation && entry.val.is_some() {
            entry.val = None;
            entry.generation = next_gen(entry.generation);
            self.free.push(root.slot);
        }
    }

    pub(crate) fn table_bytes(&self) -> usize {
        std::mem::size_of::<LiveRoots>()
            .saturating_add(crate::mem_stats::vec_bytes(&self.pinned))
            .saturating_add(crate::mem_stats::vec_bytes(&self.free))
            .saturating_add(crate::mem_stats::vec_bytes(&self.fn_free))
    }
}

impl Drop for LiveRoots {
    fn drop(&mut self) {
        unregister_live_store(self.live_id);
    }
}

/// ABA-safe monotonic object identity map (`HostCtx::object_id`), allocated lazily in
/// `Vm::object_ids` and cleared per slot as GC sweeps freed objects.
pub(crate) struct ObjIds {
    next: u64,
    map: FxHashMap<Id, u64>,
}

impl Default for ObjIds {
    fn default() -> Self {
        Self {
            next: 1,
            map: FxHashMap::default(),
        }
    }
}

impl ObjIds {
    pub(crate) fn get_or_assign(&mut self, id: Id) -> u64 {
        *self.map.entry(id).or_insert_with(|| {
            let assigned = self.next;
            let next = assigned.wrapping_add(1);
            self.next = if next == 0 { 1 } else { next };
            assigned
        })
    }

    #[inline]
    pub(crate) fn forget(&mut self, id: Id) {
        self.map.remove(&id);
    }

    pub(crate) fn table_bytes(&self) -> usize {
        std::mem::size_of::<ObjIds>().saturating_add(
            crate::mem_stats::hash_table_bytes::<(Id, u64)>(self.map.capacity()),
        )
    }
}

// ---------- LiveSession ----------

/// A single-thread, non-snapshotable live VM session ([`Runtime::live_session`]) designed for
/// high-frequency Rust-to-JS calls with zero JS trampoline overhead.
///
/// Unlike [`Session`](crate::Session), `LiveSession` is `!Send + !Sync`, supports direct
/// [`LiveSession::enter`] closures without `'static` bounds, pins values with O(1) [`Root`] handles,
/// registers GC-reclaimed single-thread closures ([`HostCtx::local_fn`]), and stores typed
/// thread-local host state ([`LiveSession::set_data`]).
pub struct LiveSession {
    program: Program,
    /// Marks `LiveSession` as `!Send + !Sync`.
    _not_send: PhantomData<Rc<()>>,
}

impl LiveSession {
    pub(crate) fn start(
        rt: &Runtime,
        code: Code<'_>,
        options: &ProgramOptions,
    ) -> Result<Self, Diagnostic> {
        let mut program = Program::live_session(rt, code, options);
        let outcome = program.drive_session_guarded(|_| {});
        match outcome.result {
            Ok(_) => {
                // LiveSession does not expose durable Session::call exports; drop SessionState
                // after startup so top-level return values are never pinned and later eval_compiled
                // / eval_module calls cross their return values normally.
                if let Some(vm) = program.session_vm() {
                    vm.session = None;
                }
                Ok(Self {
                    program,
                    _not_send: PhantomData,
                })
            }
            Err(diag) => Err(diag),
        }
    }

    fn vm(&self) -> &Vm {
        self.program
            .session_vm_ref()
            .expect("live session always owns a running VM")
    }

    fn vm_mut(&mut self) -> &mut Vm {
        self.program
            .session_vm()
            .expect("live session always owns a running VM")
    }

    fn live_id(&self) -> u64 {
        self.vm()
            .live
            .as_deref()
            .expect("live session always has LiveRoots")
            .live_id
    }

    /// Runs `f` directly inside the live VM with no `'static` bound and no JS wrapper overhead.
    ///
    /// Resets per-entry limits (`timeout_ms`, `Clock::ThreadCpu`, `slice_ms`, native stack base),
    /// runs `f(&mut ctx)`, drains ready microtasks/jobs when any are queued, runs exit GC and
    /// heap-limit accounting when not fatal, and returns `Ok(r)` or `Err(diag)` if a fatal
    /// limit/error occurred (which also sticks for all subsequent entries).
    ///
    /// Garbage collection does not run while `f(&mut ctx)` executes (so unrooted [`Val`] locals
    /// on the Rust stack stay valid, bounded by `MAX_OBJECTS` per single entry). On normal
    /// low-allocation entries with no queued microtasks, exit GC executes at most one bounded
    /// incremental step immediately after `f` returns; queued microtasks may also trigger
    /// incremental steps during draining, and high-allocation bursts that cross the GC trigger (or
    /// approach `MAX_OBJECTS` / `MAX_STRINGS`) pay down proportional debt to keep heap growth
    /// bounded. Call [`LiveSession::collect_garbage`] when entering a rest period where a full
    /// collection cycle is desired. In long-lived render loops, call [`LiveSession::take_logs`]
    /// and [`LiveSession::take_unhandled_rejections`] periodically so buffered logs and rejected
    /// promises do not accumulate.
    pub fn enter<R>(&mut self, f: impl FnOnce(&mut HostCtx<'_>) -> R) -> Result<R, Diagnostic> {
        let limits = *self.vm().limits;
        self.enter_with(&limits, f)
    }

    /// [`LiveSession::enter`] under `limits` for this call only.
    ///
    /// The call's timeouts, slice and step budget count from it, its heap limit is enforced for it, and the session's
    /// own limits are back afterwards, whether the call returns or panics (a panic fails the session, as
    /// [`LiveSession::enter`] does). The limits are checked as [`Runtime::limits`](crate::Runtime::limits) checks
    /// them, but an invalid set is refused with a `Diagnostic` rather than a panic, and leaves the session as it was.
    pub fn enter_with<R>(
        &mut self,
        limits: &Limits,
        f: impl FnOnce(&mut HostCtx<'_>) -> R,
    ) -> Result<R, Diagnostic> {
        if let Err(message) = limits.validate() {
            return Err(crate::run::diagnostic(
                crate::DiagnosticKind::ExecutionFailure,
                message,
            ));
        }
        if let Some((kind, message)) = self.vm().fatal.clone() {
            return Err(crate::run::diagnostic(kind, message));
        }
        let probe = 0u8;
        let previous = *self.vm().limits;
        let vm = self.vm_mut();
        // Settle any unsettled budget under the previous limits before saving step count and overriding limits.
        vm.settle_budget();
        let previous_steps = vm.host.meter.steps;
        let saved_heap = vm.enter_heap_limit(limits.max_heap_bytes);
        let saved_cpu = if limits.clock == crate::Clock::Wall {
            vm.cpu.take()
        } else {
            None
        };
        let previous_had_slice = vm.slice.is_some();
        let saved_slice = if limits.slice_ms.is_none() {
            vm.slice.take()
        } else {
            None
        };
        *vm.limits = *limits;

        // Restores the limits, heap meter, clock/slice state, and step budget the session had (and resets the
        // per-entry `CpuMeter` without folding discarded exit totals) however the entry ends, and poisons the VM on
        // an unwind that escapes it so a caught panic cannot leave a half-unwound VM usable.
        struct EnterGuard<'v> {
            vm: &'v mut Vm,
            previous: Limits,
            saved_heap: Option<crate::heap::SavedHeapMeter>,
            saved_cpu: Option<Box<crate::cpu::CpuMeter>>,
            saved_slice: Option<Box<crate::cpu::Slice>>,
            previous_had_slice: bool,
            previous_steps: u64,
        }
        impl Drop for EnterGuard<'_> {
            fn drop(&mut self) {
                *self.vm.limits = self.previous;
                if let Some(saved) = self.saved_heap.take() {
                    self.vm.restore_heap_limit(saved);
                }
                if self.previous.clock == crate::Clock::Wall {
                    self.vm.cpu = None;
                } else if let Some(mut c) = self.saved_cpu.take() {
                    c.reset();
                    self.vm.cpu = Some(c);
                } else if let Some(c) = &mut self.vm.cpu {
                    c.reset();
                }
                if self.previous.slice_ms.is_none() {
                    self.vm.slice = None;
                } else if let Some(s) = self.saved_slice.take() {
                    self.vm.slice = Some(s);
                } else if !self.previous_had_slice {
                    self.vm.slice = None;
                }
                self.vm.settle_budget();
                self.vm.host.meter.steps = self.previous_steps;
                self.vm.rebudget();
                if std::thread::panicking() {
                    self.vm.fatal.get_or_insert_with(|| {
                        (
                            crate::DiagnosticKind::ExecutionFailure,
                            "The host panicked during a live session call.".into(),
                        )
                    });
                }
            }
        }
        let guard = EnterGuard {
            vm,
            previous,
            saved_heap: Some(saved_heap),
            saved_cpu,
            saved_slice,
            previous_had_slice,
            previous_steps,
        };

        let now = Instant::now();
        guard.vm.start = now;
        guard.vm.start_cpu_meter();
        // When only `slice_ms` is set (no `timeout_ms`), defer `ThreadClock::current_now()`
        // until `slice_over` passes `SLICE_SLACK` so short UI entries avoid thread-CPU syscalls
        // and per-host-call `Instant::now()` reads.
        if guard.vm.limits.timeout_ms.is_some()
            && let Some(c) = &mut guard.vm.cpu
        {
            c.enter_at(now);
        }
        if guard.vm.limits.slice_ms.is_some() {
            guard.vm.slice_restart_at(now);
        }
        guard.vm.stack_base = &probe as *const u8 as usize;
        guard.vm.stack_budget = crate::run::RUN_STACK_BUDGET;
        // Each entry gets the whole step budget, as it gets the whole timeout.
        guard.vm.host.meter.steps = 0;
        guard.vm.start_handover_fuel();

        let used_before = guard.vm.gc_used();
        let span = guard.vm.host_span_at(now);
        // A panic in the host closure, in queued microtasks drained before exit, or in the interpreter under them,
        // fails the session instead of unwinding into the host: the VM may be torn, so it is not used again.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut ctx = HostCtx::new(&mut *guard.vm, span);
            let r = f(&mut ctx);
            let (vm, span) = ctx.into_parts();
            vm.end_host_span(span);
            if vm.fatal.is_none() && vm.has_pending_work() {
                vm.drain_jobs();
            }
            r
        }));
        let result = match caught {
            Ok(r) => r,
            Err(_) => {
                const MESSAGE: &str = "The host panicked during a live session call.";
                guard.vm.fatal.get_or_insert_with(|| {
                    (crate::DiagnosticKind::ExecutionFailure, MESSAGE.into())
                });
                drop(guard);
                return Err(crate::run::diagnostic(
                    crate::DiagnosticKind::ExecutionFailure,
                    MESSAGE.into(),
                ));
            }
        };
        if guard.vm.fatal.is_none() {
            guard.vm.gc_live_exit(used_before);
            guard.vm.heap_enter_end();
        }
        #[cfg(feature = "gc-stats")]
        guard.vm.publish_stats();

        let fatal = guard.vm.fatal.clone();
        drop(guard);

        if let Some((kind, message)) = fatal {
            return Err(crate::run::diagnostic(kind, message));
        }
        Ok(result)
    }

    /// Drains and returns all lines logged via `console.*` since the last call.
    ///
    /// Call periodically in long-lived render loops to avoid unbounded log buffering.
    pub fn take_logs(&mut self) -> Vec<String> {
        self.vm_mut()
            .take_logs()
            .0
            .into_iter()
            .map(|l| crate::strings::host_text(&l).into_owned())
            .collect()
    }

    /// Drains all unhandled promise rejections recorded so far and returns their formatted reasons
    /// without invoking JavaScript.
    ///
    /// Because queued unhandled rejections are GC roots until drained, call periodically in
    /// long-lived render loops so rejected promises and their reasons can be collected.
    pub fn take_unhandled_rejections(&mut self) -> Vec<String> {
        let vm = self.vm_mut();
        let unhandled = std::mem::take(&mut vm.host.unhandled);
        unhandled
            .into_iter()
            .map(|(_, reason)| crate::session::format_val_readonly(vm, reason))
            .collect()
    }

    /// Unpins a slice of [`Root`] handles in O(1) per root without entering JS.
    pub fn unroot(&mut self, roots: &[Root]) {
        if let Some(live) = self.vm_mut().live.as_deref_mut() {
            for &root in roots {
                live.remove(root);
            }
        }
    }

    /// Stores a typed single-thread host value associated with this `LiveSession`, replacing any
    /// previous value of type `T`.
    pub fn set_data<T: 'static>(&mut self, val: T) {
        store_set_data(self.live_id(), val);
    }

    /// Borrows the typed host value `T` stored on this `LiveSession`, if present.
    pub fn with_data<T: 'static, R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        store_with_data(self.live_id(), f)
    }

    /// Mutably borrows the typed host value `T` stored on this `LiveSession`, if present.
    pub fn with_data_mut<T: 'static, R>(&mut self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        store_with_data_mut(self.live_id(), f)
    }

    /// Measures and returns the live reachable heap bytes of this session in the size model of
    /// [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes).
    pub fn heap_bytes(&self) -> usize {
        let vm = self.vm();
        let bytes = crate::heap::measure(vm);
        vm.host.run.set_heap_bytes(bytes);
        bytes as usize
    }

    /// Returns a detailed breakdown of approximate heap and VM-table bytes allocated by this
    /// session. See [`AllocatedBytes`](crate::AllocatedBytes) for what is included and excluded.
    pub fn allocated_bytes(&self) -> crate::AllocatedBytes {
        self.vm().allocated_bytes()
    }

    /// Returns a detailed breakdown of approximate heap and VM-table bytes allocated by this
    /// session, deduplicating shared `Arc` allocations (`ProtoMeta`, `FuncProto`, module sources,
    /// shared host globals/buffers) against `seen_shared` across multiple sessions.
    ///
    /// Pass a fresh `seen_shared` set for each measurement pass and keep all measured sessions
    /// alive until the pass finishes so freed heap addresses are never reused mid-pass.
    pub fn allocated_bytes_dedup(
        &self,
        seen_shared: &mut std::collections::HashSet<usize>,
    ) -> crate::AllocatedBytes {
        self.vm().allocated_bytes_dedup(seen_shared)
    }

    /// Runs one bounded incremental GC step when a cycle is running or due and the VM is not busy.
    pub fn gc_step(&mut self) {
        self.vm_mut().gc_step_bounded();
    }

    /// Finishes any in-progress GC cycle and runs one complete
    /// `Idle -> Mark -> SweepWeak -> Sweep -> Trim -> Idle` collection cycle, reclaiming dead JS
    /// objects and their associated [`HostCtx::local_fn`] closures.
    pub fn collect_garbage(&mut self) {
        self.vm_mut().gc_collect_full();
    }

    /// Merges a precompiled [`CompiledModule`] into this session and executes it synchronously.
    pub fn eval_compiled(&mut self, module: &CompiledModule) -> Outcome {
        self.program
            .drive_session_guarded(|vm| crate::session::eval_compiled_in_session(vm, module))
    }

    /// Compiles `source` as a synchronous named module (respecting
    /// [`Limits::max_source_bytes`](crate::Limits::max_source_bytes)) and executes it in this
    /// session.
    pub fn eval_module(&mut self, source: &str, name: &str) -> Outcome {
        let vm = self.vm_mut();
        if vm.fatal.is_some() {
            return self.program.drive_session(|_| {});
        }
        let limit = vm.limits.source_limit();
        let metadata = vm.host.run.metadata();
        let budget = self.program.compile_stack_bytes();
        match crate::run::compile_module_guarded(source, name, false, 0, limit, budget) {
            Ok(compiled) => self.eval_compiled(&compiled),
            Err(diag) => Outcome {
                result: Err(diag),
                warnings: Vec::new(),
                logs: Vec::new(),
                truncated: false,
                metadata,
            },
        }
    }

    /// Whether this session has terminated with a fatal error (such as timeout or memory limit).
    pub fn is_fatal(&self) -> bool {
        self.vm().fatal.is_some()
    }
}

// ---------- HostCtx live-session methods ----------

impl<'a> HostCtx<'a> {
    /// Pins `v` in this [`LiveSession`]'s root table so it survives garbage collection across
    /// [`LiveSession::enter`] calls. Returns `None` outside a [`LiveSession`] or if `v` is doomed.
    pub fn root(&mut self, v: Val<'a>) -> Option<Root> {
        let vm = self.vm_mut();
        vm.live.as_deref()?;
        if vm.gc_is_doomed(v.v) {
            return None;
        }
        // SATB write barrier: keep newly rooted values alive if an incremental mark is active.
        if vm.heap.marking {
            vm.gc_shade_value(v.v);
        }
        vm.live.as_deref_mut()?.insert(v.v)
    }

    /// Resolves a pinned [`Root`] back to a [`Val`] in O(1). Returns `None` if the root was
    /// unrooted, belongs to a different [`LiveSession`], or points to a doomed slot.
    pub fn get_root(&self, root: Root) -> Option<Val<'a>> {
        let vm = self.vm();
        let v = vm.live.as_deref()?.get(root)?;
        if vm.gc_is_doomed(v) {
            return None;
        }
        Some(Val::of(v))
    }

    /// Unpins `root` in O(1). Safe no-op for stale roots, foreign roots, or outside a
    /// [`LiveSession`].
    pub fn unroot(&mut self, root: Root) {
        if let Some(live) = self.vm_mut().live.as_deref_mut() {
            live.remove(root);
        }
    }

    /// Creates a JS function backed by a single-thread Rust closure (no `Send + Sync` required).
    /// The closure is automatically reclaimed from thread-local storage when GC sweeps the JS
    /// function object.
    ///
    /// Returns `Err(TypeError)` if called outside a [`LiveSession`].
    pub fn local_fn<F>(&mut self, name: &str, f: F) -> Result<Val<'a>, Val<'a>>
    where
        F: for<'b> Fn(&mut HostCtx<'b>, Args<'b>) -> Result<Val<'b>, Val<'b>> + 'static,
    {
        let Some(live_id) = self.vm().live.as_deref().map(|l| l.live_id) else {
            return Err(
                self.type_error("HostCtx::local_fn can only be called inside a LiveSession.")
            );
        };
        let func: Rc<LocalFn> = Rc::new(f);
        let Some((slot, generation)) = insert_local_fn(live_id, func) else {
            return Err(self.type_error("Failed to register local host function."));
        };
        let vm = self.vm_mut();
        let entry = FnEntry {
            f: Callee::Local {
                live_id,
                slot,
                generation,
            },
            label: name.to_owned(),
            path: None,
            owner: None,
            installed: false,
            reclaimable: true,
        };
        let index = match vm.live.as_deref_mut().and_then(|l| l.fn_free.pop()) {
            Some(idx) => {
                vm.host.functions[idx] = entry;
                idx
            }
            None => {
                let idx = vm.host.functions.len();
                vm.host.functions.push(entry);
                idx
            }
        };
        let fn_name = crate::strings::external_text(name.to_owned());
        let made = crate::host::native(
            vm,
            &fn_name,
            0,
            crate::host::host_native,
            Value::Num(index as f64),
        );
        Ok(Val::of(made))
    }

    /// Stores a typed single-thread host value on the enclosing [`LiveSession`]. No-op outside a
    /// [`LiveSession`].
    pub fn set_data<T: 'static>(&mut self, val: T) {
        if let Some(live_id) = self.vm().live.as_deref().map(|l| l.live_id) {
            store_set_data(live_id, val);
        }
    }

    /// Borrows the typed host value `T` on the enclosing [`LiveSession`], if present.
    pub fn with_data<T: 'static, R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        let live_id = self.vm().live.as_deref()?.live_id;
        store_with_data(live_id, f)
    }

    /// Mutably borrows the typed host value `T` on the enclosing [`LiveSession`], if present.
    pub fn with_data_mut<T: 'static, R>(&mut self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let live_id = self.vm().live.as_deref()?.live_id;
        store_with_data_mut(live_id, f)
    }
}

// `Vm`, `Session`, and `Program` remain `Send` even with `LiveSession` support.
const _: () = {
    const fn is_send<T: Send>() {}
    is_send::<Vm>();
    is_send::<crate::Session>();
    is_send::<Program>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{FROZEN, Kind, Obj};

    #[test]
    fn doomed_values_rejected_in_sweep_weak_and_sweep() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session(
                "const wm = new WeakMap(); wm.set({}, 1); return undefined;",
                &ProgramOptions::new(),
            )
            .unwrap();

        // Pin a live object and also create an unreferenced (doomed) object directly on the heap.
        let (live_id, doomed_id, live_root) = {
            let vm = session.vm_mut();
            let live_obj = vm.alloc(Obj::new(None, Kind::Ordinary));
            vm.heap[live_obj as usize].flags |= FROZEN;
            let doomed_obj = vm.alloc(Obj::new(None, Kind::Ordinary));
            vm.heap[doomed_obj as usize].flags |= FROZEN;
            let live_root = vm
                .live
                .as_deref_mut()
                .unwrap()
                .insert(Value::Obj(live_obj))
                .unwrap();
            (live_obj, doomed_obj, live_root)
        };

        // Run GC up to SweepWeak (or Sweep if WeakMap wasn't reached): allocate a WeakMap root so
        // marking reaches a weak table and enters SweepWeak (`Phase::Mark && !heap.marking`).
        let wm_root = session
            .enter(|ctx| {
                let wm = ctx
                    .eval_module(
                        "const m = new WeakMap(); for (let i = 0; i < 64; i++) m.set({}, i); return m;",
                        "wm.js",
                    )
                    .unwrap();
                ctx.root(wm).unwrap()
            })
            .unwrap();

        // Advance incremental GC step by step to observe SweepWeak and Sweep phases.
        let vm = session.vm_mut();
        // Force a fresh cycle, then allocate enough transient objects after `live_id` so the
        // next `Sweep` spans multiple steps (pausing with `live_id < obj_sweep.0 < doomed_2`).
        vm.gc_collect_full();
        for _ in 0..4000 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let doomed_2 = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.heap[doomed_2 as usize].flags |= FROZEN;

        // Start a cycle manually via gc_step_bounded by requesting collection, then step until
        // `doomed_2` becomes doomed (in SweepWeak or ahead of obj_sweep cursor in Sweep).
        let mut saw_doomed = false;
        let mut saw_live_behind_sweep = false;
        // Trigger a cycle via allocation or directly starting GC.
        vm.gc_start_for_test();
        for _ in 0..10_000 {
            if vm.gc_is_doomed(Value::Obj(doomed_2)) {
                saw_doomed = true;
                // Verify HostCtx rejects doomed_2 for root, get_root, is_frozen, object_id, and set_global.
                let mut ctx = HostCtx::new(vm, None);
                let doomed_val = Val::of(Value::Obj(doomed_2));
                assert!(ctx.root(doomed_val).is_none());
                assert!(!ctx.is_frozen(doomed_val));
                assert!(ctx.object_id(doomed_val).is_none());
                // Live root must STILL resolve cleanly!
                let kept = ctx.get_root(live_root).expect("live root must stay valid");
                assert!(ctx.is_frozen(kept));
                assert!(ctx.object_id(kept).is_some());
                // Also verify a synthetic root pointing to doomed_2 is rejected by get_root!
                let synthetic = ctx
                    .vm_mut()
                    .live
                    .as_deref_mut()
                    .unwrap()
                    .insert(Value::Obj(doomed_2))
                    .unwrap();
                assert!(ctx.get_root(synthetic).is_none());
                ctx.unroot(synthetic);
            }
            if !vm.gc_is_doomed(Value::Obj(live_id)) && vm.gc_in_sweep_past(live_id) {
                saw_live_behind_sweep = true;
                let ctx = HostCtx::new(vm, None);
                assert!(ctx.get_root(live_root).is_some());
            }
            if vm.gc_step_one_for_test() {
                break;
            }
        }
        assert!(
            saw_doomed,
            "expected to observe doomed object during SweepWeak/Sweep"
        );
        assert!(
            saw_live_behind_sweep,
            "expected to observe live object behind sweep cursor"
        );
        let _ = doomed_id;
        session.unroot(&[live_root, wm_root]);
    }

    #[test]
    fn enter_without_microtasks_runs_single_gc_step() {
        if std::env::var_os("PSYCHOSCRIPT_GC_STRESS").is_some_and(|v| v == "1") {
            return;
        }
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();

        // Retain 40,000 objects so `trigger` (~80k) sits well above the mid-cycle debt check
        // and marking does not finish in a single step.
        let keep_root = session
            .enter(|ctx| {
                let mut items = Vec::with_capacity(40_000);
                for _ in 0..40_000 {
                    items.push(ctx.object());
                }
                let arr = ctx.array(&items);
                ctx.root(arr).unwrap()
            })
            .unwrap();
        session.collect_garbage();

        // Start a fresh cycle (`Phase::Mark`, debt = 0), then allocate 768 objects with no
        // queued microtasks. One step spends MAX_WORK/MUL (512), leaving 256 >= STEP so
        // `gc_pending()` stays true; a duplicate step inside empty `drain_jobs()` would drain
        // the remaining 256 debt and leave `gc_pending() == false`.
        session.vm_mut().gc_start_for_test();
        session
            .enter(|ctx| {
                for _ in 0..768 {
                    let _ = ctx.object();
                }
            })
            .unwrap();
        assert!(
            session.vm().gc_pending(),
            "empty drain_jobs() must not consume a second GC step during enter()"
        );
        session.unroot(&[keep_root]);
    }
}
