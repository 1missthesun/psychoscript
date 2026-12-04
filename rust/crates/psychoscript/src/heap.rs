//! `Limits::max_heap_bytes`: how much a run's heap may hold, as the reference measures it (`src/runtime/heap.ts`).
//! The heap is measured, not the process: everything the run can still reach, in a size model both implementations
//! share, so a measurement is the same on every platform and garbage never counts.
//!
//! - An object made by the run: `OBJECT_BYTES`, plus `PROPERTY_BYTES` per own property, plus `ELEMENT_BYTES` per
//!   array element or argument (holes included), `ENTRY_BYTES` per Map or Set entry, and `ENTRY_BYTES` per reachable
//!   WeakMap or WeakSet entry whose key is reachable (ephemerons). A function's `name` and `length` are part of it,
//!   an accessor's own object part of its property, and the program body's function object, which the reference has
//!   none of, counts nothing.
//! - A typed array's storage: one per byte, once for every view and `ArrayBuffer` that shares it.
//! - What the fresh runtime made (built-ins, host globals, and the lazy groups of built-ins it sets up later) counts
//!   nothing, though the objects the program stored on it do.
//! - A string value or dynamically interned property key: `STRING_BYTES` plus two per UTF-16 code unit, once per
//!   live string allocation (`StrId`). Compile-time/built-in property keys count as part of their property, an error's
//!   `stack` text as part of the error, and a built-in's own texts nothing.
//! - A BigInt wider than 128 bits: `BIGINT_BYTES` plus one per magnitude byte (`bits.div_ceil(8)`), once per
//!   distinct value (BigInts are interned). Smaller BigInts count nothing.
//!
//! Measuring walks the reachable heap (`reach.rs`), so it is paced by allocation: the run counts roughly what it
//! allocated since the last measurement (objects and strings made, what concatenations copy, array contents, elements
//! and properties added at once, and `FUEL_BYTES` per unit of the reference's fuel for the rest), and measures again at
//! its next safe point once that could have taken it past the limit (the allocation that makes it so asks for one,
//! which is after its instruction at the latest: `Vm::heap_soon`), and always as its body returns (its bindings
//! still live) and when the run ends. Over the limit, the run stops with `MemoryLimitExceeded`. When the
//! measurements between the first and the last fall differs from the reference's; what each one finds is the same.

use rustc_hash::FxHashMap;

use crate::DiagnosticKind;
use std::sync::Arc;

use crate::object::{Kind, Obj};
use crate::reach::Ref;
use crate::strings::{Atom, StrId};
use crate::value::{Id, Value};
use crate::vm::Vm;

pub(crate) const OBJECT_BYTES: u64 = 64;
pub(crate) const PROPERTY_BYTES: u64 = 32;
pub(crate) const ELEMENT_BYTES: u64 = 16;
pub(crate) const ENTRY_BYTES: u64 = 32;
pub(crate) const STRING_BYTES: u64 = 16;
pub(crate) const BIGINT_BYTES: u64 = 16;
/// What a unit of fuel is assumed to allocate, for growth nothing else counts (`push`, a property added).
pub(crate) const FUEL_BYTES: u64 = 2;

/// One run's pacing of measurements against its limit, or at its waits for the host when it has none.
pub(crate) struct HeapMeter {
    pub(crate) limit: Option<u64>,
    /// Measures at the run's waits for the host too ([`Runtime::measure_heap`](crate::Runtime::measure_heap)).
    waits: bool,
    /// Roughly what the run allocated since the last measurement.
    pub(crate) debt: u64,
    /// The last measurement, or `None` before the first one of a restored run.
    live: Option<u64>,
    /// Objects and strings in the arenas as of the last look, whose growth is charged.
    objects: usize,
    strings: usize,
    /// The debt at which a measurement is due (`due`), kept for the charges to compare with.
    due_at: u64,
    /// Roughly what the run allocated since the collector last finished a cycle. A measurement counts what the run
    /// can reach, not what it holds: this much may be garbage the collector has yet to free.
    uncollected: u64,
}

impl HeapMeter {
    fn due(&self) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        match self.live {
            None => true,
            Some(live) => self.debt >= limit.saturating_sub(live).max(limit / 16),
        }
    }

    /// At a wait for the host: once the run allocated a sixteenth of what it last reached, the pacing of a limit's
    /// last stretch.
    fn due_at_wait(&self) -> bool {
        match self.live {
            None => true,
            Some(live) => self.debt > 0 && self.debt >= live / 16,
        }
    }

    /// The collector finished a cycle.
    pub(crate) fn collected(&mut self) {
        self.uncollected = 0;
    }

    /// Charges any uncharged object growth up to `old_len` and resets the high-water mark after the collector frees
    /// slots at the heap's end.
    pub(crate) fn on_heap_truncate(&mut self, old_len: usize, new_len: usize) {
        self.debt += old_len.saturating_sub(self.objects) as u64 * OBJECT_BYTES;
        self.objects = new_len;
    }
}

impl Vm {
    /// Starts pacing measurements once the run is set up, if it has a heap limit or measures at its waits; a restored
    /// run measures at its first safe point under a limit, else at its first wait.
    pub(crate) fn start_heap_meter(&mut self, restored: bool, waits: bool) {
        let limit = self.limits.max_heap_bytes;
        self.heap_meter = (limit.is_some() || waits).then(|| {
            Box::new(HeapMeter {
                limit,
                waits,
                debt: 0,
                live: if restored { None } else { Some(0) },
                objects: self.heap.len(),
                strings: self.atoms.bufs.len(),
                due_at: match limit {
                    Some(limit) if !restored => limit,
                    Some(_) => 0,
                    None => u64::MAX,
                },
                uncollected: 0,
            })
        });
    }

    /// Runs `setup`, a lazy group's, noting the objects and strings it makes as built-ins, meter or not: a state saved
    /// without one may resume with one.
    pub(crate) fn making_builtins(&mut self, setup: fn(&mut Vm)) {
        let len = self.heap.len();
        let outer = self.gc.record_made();
        // Its strings go at the end, as built-in names do, so they are the ones past `str_len`: freed slots wait.
        let str_len = self.atoms.bufs.len();
        let str_free =
            (!self.atoms.gc.free.is_empty()).then(|| std::mem::take(&mut self.atoms.gc.free));
        setup(self);
        if let Some(free) = str_free {
            // Only a collection step frees strings, and steps run only at safe points, never inside setup.
            debug_assert!(self.atoms.gc.free.is_empty());
            self.atoms.gc.free = free;
        }
        let made = self.gc.made(outer);
        self.lazy_builtins.extend(made);
        self.lazy_builtins.extend(len as Id..self.heap.len() as Id);
        for id in str_len..self.atoms.bufs.len() {
            self.atoms.set_builtin(id as StrId);
        }
    }

    /// Charges the heap meter with `bytes` an instruction or built-in adds to an existing array or object, which
    /// allocates no object or string the arenas' growth would count.
    #[inline]
    pub(crate) fn charge_heap(&mut self, bytes: u64) {
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt = m.debt.saturating_add(bytes);
            if m.debt >= m.due_at {
                self.heap_soon();
            }
        }
    }

    /// Ahead of a charge of `bytes` (a string's text, an array's elements, a byte array's storage): when it makes a
    /// measurement due, the run's next step is the safe point for it. A program that allocates much in few steps (a
    /// large array or string each time round a loop) would otherwise run on to the point its fuel brings, up to
    /// 10,000 steps and as many allocations away.
    #[inline]
    pub(crate) fn heap_ahead(&mut self, bytes: u64) {
        if let Some(m) = self.heap_meter.as_deref()
            && m.debt.saturating_add(bytes) >= m.due_at
        {
            self.heap_soon();
        }
    }

    /// Charges the heap meter with `n` elements added to an existing array at once.
    #[cold]
    #[inline(never)]
    pub(crate) fn charge_elements(&mut self, n: usize) {
        self.charge_heap(n as u64 * ELEMENT_BYTES);
    }

    /// Charges the heap meter with the own properties `id` gained since it had `before`.
    pub(crate) fn charge_props(&mut self, id: Id, before: usize) {
        let now = self.heap[id as usize].props.len();
        self.charge_heap(now.saturating_sub(before) as u64 * PROPERTY_BYTES);
    }

    /// Charges what the arenas grew by, and `fuel` units of the reference's fuel.
    fn heap_charge(&mut self, fuel: u64) {
        let (objects, strings) = (self.heap.len(), self.atoms.bufs.len());
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return;
        };
        m.debt += objects.saturating_sub(m.objects) as u64 * OBJECT_BYTES
            + strings.saturating_sub(m.strings) as u64 * STRING_BYTES
            + fuel * FUEL_BYTES;
        m.objects = objects;
        m.strings = strings;
    }

    /// A safe point after `fuel` units of the reference's fuel: measures the heap when that is due.
    #[cold]
    pub(crate) fn heap_point(&mut self, fuel: u64) {
        self.heap_charge(fuel);
        if self.heap_meter.as_deref().is_some_and(HeapMeter::due) {
            self.heap_measure();
        }
    }

    /// The body is returning `v`: the heap is measured once more, with the body's own bindings still on the stack, and
    /// `v` among them, as they are as it ends.
    #[cold]
    pub(crate) fn heap_body_end(&mut self, v: Value) {
        if self.fatal.is_some() || !self.heap_limited() {
            return;
        }
        self.heap_charge(0);
        self.push(v);
        self.heap_measure();
        self.pop();
    }

    /// The run stopped to wait for the host: with [`Runtime::measure_heap`](crate::Runtime::measure_heap), measures
    /// when it allocated enough since the last measurement, so [`Run::heap_bytes`](crate::Run::heap_bytes) stays
    /// current for an idle run.
    #[cold]
    pub(crate) fn heap_wait(&mut self) {
        if self.fatal.is_some()
            || self.outcome.is_some()
            || self.replay_meter.is_some()
            || !self.heap_meter.as_deref().is_some_and(|m| m.waits)
        {
            return;
        }
        self.heap_charge(0);
        if self
            .heap_meter
            .as_deref()
            .is_some_and(HeapMeter::due_at_wait)
        {
            self.heap_measure();
        }
    }

    /// The run ended: what it leaves reachable, its value among it, is measured once more against the limit.
    pub(crate) fn heap_final(&mut self) {
        if self.fatal.is_none() && self.heap_limited() {
            self.heap_measure();
        }
    }

    /// End of a `LiveSession::enter` call: charges arena growth, measures whenever the limit
    /// could have been exceeded (including Rust-side `HostCtx::set` mutations), and updates
    /// `measure_heap` waits when enabled.
    pub(crate) fn heap_enter_end(&mut self) {
        if self.fatal.is_some() || self.heap_meter.is_none() {
            return;
        }
        self.heap_charge(0);
        let over_estimate = self.heap_meter.as_deref().is_some_and(|m| {
            m.due()
                || m.limit.is_some_and(|limit| {
                    m.live
                        .is_none_or(|live| live.saturating_add(m.debt) > limit)
                })
        });
        if over_estimate {
            self.heap_measure();
        } else {
            self.heap_wait();
        }
    }

    fn heap_limited(&self) -> bool {
        self.heap_meter
            .as_deref()
            .is_some_and(|m| m.limit.is_some())
    }

    /// Measures the heap; over the limit, the run stops at its next check, which no handler sees. Under it, once the
    /// run has allocated half the limit since the collector last finished a cycle, it collects, whole, at its next
    /// safe point (`Vm::gc_whole_soon`): the collector paces itself by slots, and a few large arrays or strings are
    /// too few slots for it to start, however many bytes they are.
    fn heap_measure(&mut self) {
        let bytes = measure(self);
        self.host.run.set_heap_bytes(bytes);
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return;
        };
        m.uncollected += m.debt;
        m.live = Some(bytes);
        m.debt = 0;
        let Some(limit) = m.limit else {
            return;
        };
        m.due_at = limit.saturating_sub(bytes).max(limit / 16);
        if bytes <= limit || self.fatal.is_some() {
            if m.uncollected >= limit / 2 && self.fatal.is_none() {
                self.gc_whole_soon();
            }
            return;
        }
        let message = format!("Execution exceeded its memory limit of {limit} bytes.");
        self.fatal = Some((DiagnosticKind::MemoryLimitExceeded, message));
        self.stop_soon();
    }
}

/// Size of a heap BigInt in the shared model, independent of internal storage: `BIGINT_BYTES` plus its
/// magnitude in bytes once wider than 128 bits, else `0`.
pub(crate) fn bigint_bytes(n: &crate::builtins::bigint::BigNum) -> u64 {
    match n {
        crate::builtins::bigint::BigNum::Large(b) if b.bits() > 128 => {
            BIGINT_BYTES + b.bits().div_ceil(8)
        }
        _ => 0,
    }
}

/// What the run can still reach, in the size model above.
pub(crate) fn measure(vm: &Vm) -> u64 {
    let mut w = Walk {
        vm,
        objects: vec![false; vm.heap.len()],
        cells: vec![false; vm.cells.len()],
        strings: vec![false; vm.atoms.bufs.len()],
        atoms: vec![false; vm.atoms.atom_str.len()],
        work: Vec::new(),
        weak: Vec::new(),
        bytes: 0,
    };
    crate::reach::roots_but(vm, true, &mut |r| w.see(r));
    let stack = vm.atoms.map.get("stack");
    let named = [Some(&vm.names.name), Some(&vm.names.length)];
    let base = vm.snapshot_base.heap;
    let mut own = vec![false; vm.heap.len().saturating_sub(base)];
    for id in &vm.lazy_builtins {
        if let Some(b) = (*id as usize)
            .checked_sub(base)
            .and_then(|i| own.get_mut(i))
        {
            *b = true;
        }
    }
    // O(N + E) ephemeron fixpoint: each reachable `WeakMap` is scanned once, parking values whose keys are not yet
    // visited in `waiting` and releasing them as soon as their key is popped.
    let mut scanned_weak = 0;
    let mut waiting: FxHashMap<Id, Vec<Value>> = FxHashMap::default();
    loop {
        while let Some(id) = w.work.pop() {
            if !waiting.is_empty()
                && let Some(vals) = waiting.remove(&id)
            {
                for v in vals {
                    w.value(v);
                }
            }
            let o = &vm.heap[id as usize];
            if let Kind::BigInt(n) = &o.kind {
                w.bytes += bigint_bytes(n);
                continue;
            }
            if (id as usize) < base || own[id as usize - base] {
                // A built-in: what the program stored on it counts, its own names and texts do not.
                crate::reach::children(o, &mut |r| {
                    if !matches!(r, Ref::Str(_)) {
                        w.see(r)
                    }
                });
                continue;
            }
            if matches!(o.kind, Kind::WeakMap(_) | Kind::WeakSet(_)) {
                w.weak.push(id);
            }
            w.bytes += object_bytes(vm, o);
            // A typed array's storage counts once, whole, however many views and `ArrayBuffer`s share it.
            if let Kind::Storage(data) = &o.kind {
                w.bytes += data.len() as u64;
            }
            // An error's `stack` text counts as part of the error, a function's `name` and `length` as part of it.
            let skip: &[Option<&Atom>] = match &o.kind {
                Kind::Error(_) => &[stack, stack],
                Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => &named,
                _ => &[],
            };
            if skip.is_empty() {
                crate::reach::children(o, &mut |r| w.see(r));
                continue;
            }
            crate::reach::head(o, &mut |r| w.see(r));
            for p in &o.props.items {
                if !skip.contains(&Some(&p.key)) {
                    w.see(Ref::Atom(p.key));
                    w.value(p.value());
                }
            }
        }
        if scanned_weak >= w.weak.len() {
            break;
        }
        while scanned_weak < w.weak.len() {
            let id = w.weak[scanned_weak];
            scanned_weak += 1;
            if let Kind::WeakMap(m) = &vm.heap[id as usize].kind {
                for &(k, v) in m.iter() {
                    let Value::Obj(kid) = k else {
                        w.value(k);
                        w.value(v);
                        continue;
                    };
                    if w.objects.get(kid as usize) == Some(&true) {
                        w.value(v);
                    } else {
                        waiting.entry(kid).or_default().push(v);
                    }
                }
            }
        }
        if w.work.is_empty() {
            break;
        }
    }
    for &id in &w.weak {
        if let Kind::WeakMap(m) | Kind::WeakSet(m) = &vm.heap[id as usize].kind {
            let live = m
                .iter()
                .filter(|(k, _)| match *k {
                    Value::Obj(kid) => w.objects.get(kid as usize) == Some(&true),
                    _ => true,
                })
                .count();
            w.bytes += ENTRY_BYTES * live as u64;
        }
    }
    w.bytes
}

fn object_bytes(vm: &Vm, o: &Obj) -> u64 {
    let props = match &o.kind {
        // A function's own `name` and `length` count as part of it.
        Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => o
            .props
            .items
            .iter()
            .filter(|p| p.key != vm.names.name && p.key != vm.names.length)
            .count(),
        _ => o.props.len(),
    };
    let own = OBJECT_BYTES + PROPERTY_BYTES * props as u64;
    match &o.kind {
        // An accessor's own object is part of its property; a buffer's storage counts as its bytes.
        // A BigInt is counted in `measure` before the built-in skip.
        Kind::Accessor(_) | Kind::Storage(_) | Kind::BigInt(_) => 0,
        // The program's body, which the reference runs with no function object.
        Kind::Closure(c) if vm.protos.first().is_some_and(|p| Arc::ptr_eq(p, &c.proto)) => 0,
        Kind::Array(items) | Kind::Arguments(items) => own + ELEMENT_BYTES * items.len() as u64,
        Kind::Map(m) | Kind::Set(m) => own + ENTRY_BYTES * m.live as u64,
        Kind::WeakMap(_) | Kind::WeakSet(_) => own,

        _ => own,
    }
}

struct Walk<'v> {
    vm: &'v Vm,
    objects: Vec<bool>,
    cells: Vec<bool>,
    strings: Vec<bool>,
    atoms: Vec<bool>,
    work: Vec<Id>,
    weak: Vec<Id>,
    bytes: u64,
}

impl Walk<'_> {
    fn see(&mut self, r: Ref) {
        match r {
            Ref::Obj(id) => {
                if let Some(seen) = self.objects.get_mut(id as usize)
                    && !*seen
                {
                    *seen = true;
                    self.work.push(id);
                }
            }
            Ref::Str(s) => self.string(s),
            Ref::Cell(c) => {
                if let Some(seen) = self.cells.get_mut(c as usize)
                    && !*seen
                {
                    *seen = true;
                    self.value(self.vm.cells[c as usize].get());
                }
            }
            Ref::Atom(a) => self.atom(a),
        }
    }

    fn atom(&mut self, a: Atom) {
        if (a as usize) < self.vm.snapshot_base.atoms {
            return;
        }
        match self.atoms.get_mut(a as usize) {
            Some(seen) if !*seen => *seen = true,
            _ => return,
        }
        let Some(&s) = self.vm.atoms.atom_str.get(a as usize) else {
            return;
        };
        if s == crate::strings::NO_ATOM {
            return;
        }
        if s as usize >= self.vm.atoms.bufs.len() || self.vm.atoms.is_builtin(s) {
            return;
        }
        self.string(s);
    }

    fn value(&mut self, v: Value) {
        match v {
            Value::Obj(id) => self.see(Ref::Obj(id)),
            Value::Big(id) if crate::builtins::bigint::on_heap(id) => self.see(Ref::Obj(id)),
            Value::Str(s) => self.string(s),
            _ => {}
        }
    }

    fn string(&mut self, s: u32) {
        let i = s as usize;
        if self.strings.get(i) != Some(&false) {
            return;
        }
        self.strings[i] = true;
        let r = self.vm.atoms.sref(s);
        self.bytes += STRING_BYTES + 2 * r.len16() as u64;
    }
}
