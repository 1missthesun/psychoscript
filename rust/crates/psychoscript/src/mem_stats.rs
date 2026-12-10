//! Detailed heap and VM-table allocation breakdown ([`AllocatedBytes`]) for a PsychoScript VM.
//!
//! Unlike [`crate::heap::measure`] (the portable, deterministic size model for
//! [`crate::Limits::max_heap_bytes`]), this module accounts for real Rust heap allocations:
//! unoccupied `Heap` chunk slabs, per-object `Props` and `Kind` backing buffers, bytecode
//! prototypes and inline caches, shared `Arc` metadata (deduplicated across VMs via a shared
//! pointer set), string/atom interner arenas, VM execution and GC tables, and host bindings.
//!
//! Because some third-party or type-erased structures do not expose their internal allocations,
//! values are a close lower-bound approximation rather than an allocator-exact RSS figure:
//! - Compiled `regress::Regex` automaton tables are opaque and excluded (only `RegExpData`,
//!   `source`, and `flags` capacities are counted).
//! - Heap buffers owned inside type-erased [`LiveSession::set_data`](crate::LiveSession::set_data)
//!   values and [`HostCtx::local_fn`](crate::HostCtx::local_fn) closures are opaque (only the
//!   outer `Box<dyn Any>` / `Rc<dyn Fn>` concrete sizes via `size_of_val` are counted).
//! - `hashbrown` trailing SIMD control-group padding bytes are excluded (bucket count plus one
//!   control byte per bucket is counted).
//! - Excess capacity inside `url::Url` strings and `num_bigint::BigInt` digit buffers is excluded
//!   (active length / limb count is counted).
//! - Opaque `HostFunction`, `DurableFunction`, `Namespace`, and `StreamingResponse` internals are
//!   excluded.
//! - Re-entrant `RefCell::try_borrow` (on `LIVE_STORES` / `object_ids`) and `Mutex::try_lock` (on
//!   `SharedBytes`) return `0` on contention rather than panicking or blocking.

use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::mem::size_of;
use std::ops::AddAssign;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::bytecode::{Capture, FuncProto, ModuleSource, Op, ProtoMeta};
use crate::conversion::Request as ConvertRequest;
use crate::cross::{Cross, Step, Visit};
use crate::data::Data;
use crate::host::{
    FnEntry, HostExtra, HostProviders, InFlight, Queued, Restart, Settled, Settlement,
};
use crate::host_function::{HostError, HostValue, SharedBytes};
use crate::object::{
    Accessor, AsyncGen, Closure, Combinator, Failure, GenState, Kind, Obj, OrderedMap, PromiseData,
    Thrown,
};
use crate::strings::Strings;
use crate::value::{Id, Value};
use crate::vm::{Frame, Job, LoadedCodeState, SavedFrame, Vm};

/// Detailed breakdown of approximate heap and VM-table memory allocated by a PsychoScript VM or
/// session, in bytes.
///
/// Use [`LiveSession::allocated_bytes`](crate::LiveSession::allocated_bytes) or
/// [`Session::allocated_bytes`](crate::Session::allocated_bytes) for a single session, or pass a
/// fresh `HashSet<usize>` to `allocated_bytes_dedup` across multiple live sessions sharing
/// `BootImage`, `CompiledModule`, or runtime host globals to avoid double-counting shared `Arc`
/// allocations.
///
/// Results are a close lower-bound approximation; opaque internals are excluded:
/// - `regress::Regex` compiled automaton tables,
/// - nested heap buffers inside type-erased `LiveSession::set_data` / `HostCtx::local_fn`
///   closures (outer `Box<dyn Any>` / `Rc<dyn Fn>` inline sizes are counted via `size_of_val`),
/// - `hashbrown` trailing SIMD control-group padding bytes,
/// - excess capacity inside `url::Url` strings and `num_bigint::BigInt` digit vectors,
/// - opaque `HostFunction` / `DurableFunction` / `Namespace` / `StreamingResponse` internals,
/// - `try_borrow` / `try_lock` entries that are currently borrowed/locked (counted as `0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocatedBytes {
    /// Heap object chunk slabs (`chunks` capacities * `size_of::<Obj>()`) plus owned `base` slab.
    pub heap_chunks: usize,
    /// Per-object `Props` and `Kind` dynamic heap allocations (arrays, maps, sets, closures,
    /// buffers, regexes, etc.).
    pub heap_payload: usize,
    /// Per-VM owned bytecode prototypes (`FuncProto` struct, `code`, `ic`, VM-owned `ProtoMeta`,
    /// and the `protos` vector capacity).
    pub protos_owned: usize,
    /// Shared `Arc<ProtoMeta>` and shared `Arc<FuncProto>` allocations deduplicated across VMs via
    /// `seen_shared`.
    pub protos_shared: usize,
    /// String and atom interner arenas (`bufs`, `grow`, `wtf`, `map`, `atom_str`, `atom_index`,
    /// and owned UTF-8/UTF-16 heap buffers).
    pub atoms: usize,
    /// VM execution, global, constant, GC mark/free, pending inbox/result, and loaded-code tables
    /// (`cells`, `stack`, `frames`, `spare_frames`, `globals`, `global_names`, `global_map`,
    /// `consts`, GC mark/free vectors, `loaded_code`, `inbox`, `result_data`, `lends`, etc.).
    pub vm_tables: usize,
    /// Host function tables, shared host globals/modules (deduped via `seen_shared`), in-flight
    /// call payloads, live-session roots, and thread-local `LiveSession` closures and host data.
    pub host: usize,
}

impl AllocatedBytes {
    /// Total allocated bytes across all categories (saturating on overflow).
    pub fn total(&self) -> usize {
        self.heap_chunks
            .saturating_add(self.heap_payload)
            .saturating_add(self.protos_owned)
            .saturating_add(self.protos_shared)
            .saturating_add(self.atoms)
            .saturating_add(self.vm_tables)
            .saturating_add(self.host)
    }
}

impl AddAssign for AllocatedBytes {
    fn add_assign(&mut self, rhs: Self) {
        self.heap_chunks = self.heap_chunks.saturating_add(rhs.heap_chunks);
        self.heap_payload = self.heap_payload.saturating_add(rhs.heap_payload);
        self.protos_owned = self.protos_owned.saturating_add(rhs.protos_owned);
        self.protos_shared = self.protos_shared.saturating_add(rhs.protos_shared);
        self.atoms = self.atoms.saturating_add(rhs.atoms);
        self.vm_tables = self.vm_tables.saturating_add(rhs.vm_tables);
        self.host = self.host.saturating_add(rhs.host);
    }
}

/// Control-block overhead of `Arc<T>` / `Rc<T>` (strong + weak reference counts).
#[inline]
pub(crate) const fn arc_overhead() -> usize {
    size_of::<usize>().saturating_mul(2)
}

#[inline]
pub(crate) fn vec_bytes<T>(v: &Vec<T>) -> usize {
    v.capacity().saturating_mul(size_of::<T>())
}

#[inline]
fn deque_bytes<T>(d: &VecDeque<T>) -> usize {
    d.capacity().saturating_mul(size_of::<T>())
}

/// Approximate bucket-table allocation for `hashbrown`-backed `HashMap`/`HashSet` with entry type
/// `T` (`(K, V)` for maps, `K` for sets) and `capacity() == cap` (excluding trailing SIMD control
/// group padding).
#[inline]
pub(crate) fn hash_table_bytes<T>(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap
        .saturating_mul(8)
        .div_ceil(7)
        .max(4)
        .checked_next_power_of_two()
        .unwrap_or(cap);
    buckets.saturating_mul(size_of::<T>().saturating_add(1))
}

#[inline]
fn arc_addr<T>(arc: &Arc<T>) -> usize {
    Arc::as_ptr(arc) as usize
}

#[inline]
fn arc_str_addr(arc: &Arc<str>) -> usize {
    Arc::as_ptr(arc) as *const u8 as usize
}

#[inline]
fn arc_slice_addr<T>(arc: &Arc<[T]>) -> usize {
    Arc::as_ptr(arc) as *const T as usize
}

/// Accounts for an `Arc<str>`, deduplicating via `seen_shared` when shared externally.
fn arc_str_bytes(s: &Arc<str>, seen_shared: &mut HashSet<usize>) -> usize {
    if Arc::strong_count(s) == 1 || seen_shared.insert(arc_str_addr(s)) {
        arc_overhead().saturating_add(s.len())
    } else {
        0
    }
}

/// Accounts for an `Arc<[T]>` control block + slice payload, deduplicating via `seen_shared` when
/// shared. Pass `count_empty = false` when skipping empty slices (e.g. shared `vm.no_upvals`
/// references on closures/frames).
fn arc_slice_bytes<T>(
    slice: &Arc<[T]>,
    seen_shared: &mut HashSet<usize>,
    count_empty: bool,
) -> usize {
    if !count_empty && slice.is_empty() {
        return 0;
    }
    if Arc::strong_count(slice) == 1 || seen_shared.insert(arc_slice_addr(slice)) {
        arc_overhead().saturating_add(slice.len().saturating_mul(size_of::<T>()))
    } else {
        0
    }
}

fn shared_bytes_bytes(sb: &SharedBytes, seen_shared: &mut HashSet<usize>) -> usize {
    if sb.is_unique() || seen_shared.insert(sb.addr()) {
        arc_overhead()
            .saturating_add(size_of::<Mutex<Vec<u8>>>())
            .saturating_add(sb.try_capacity())
    } else {
        0
    }
}

/// Iteratively accounts for heap allocations inside a [`HostValue`] without recursing on the call
/// stack, deduplicating shared `TypedArray` buffers via `seen_shared`.
fn host_value_bytes(root: &HostValue, seen_shared: &mut HashSet<usize>) -> usize {
    let mut total = 0usize;
    let mut stack: Vec<&HostValue> = vec![root];
    while let Some(v) = stack.pop() {
        match v {
            HostValue::Undefined
            | HostValue::Null
            | HostValue::Bool(_)
            | HostValue::Number(_)
            | HostValue::Date(_)
            | HostValue::Function(_)
            | HostValue::Durable(_)
            | HostValue::Namespace(_)
            | HostValue::Response(_)
            | HostValue::FunctionMarker
            | HostValue::Interrupt => {}
            HostValue::String(s) => {
                total = total.saturating_add(s.heap_bytes());
            }
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => {
                total = total
                    .saturating_add(size_of::<crate::LabeledValue>())
                    .saturating_add(l.labels().len() * size_of::<crate::Label>());
                stack.push(l.value());
            }
            HostValue::Array(items) => {
                total = total.saturating_add(vec_bytes(items));
                for item in items.iter().flatten() {
                    stack.push(item);
                }
            }
            HostValue::Object(fields) => {
                total = total.saturating_add(vec_bytes(fields));
                for (k, val) in fields {
                    total = total.saturating_add(k.heap_bytes());
                    stack.push(val);
                }
            }
            HostValue::Map(entries) => {
                total = total.saturating_add(vec_bytes(entries));
                for (k, val) in entries {
                    stack.push(k);
                    stack.push(val);
                }
            }
            HostValue::Set(items) => {
                total = total.saturating_add(vec_bytes(items));
                for item in items {
                    stack.push(item);
                }
            }
            HostValue::Error(e) | HostValue::Located(e) => {
                total = total
                    .saturating_add(size_of::<HostError>())
                    .saturating_add(e.name.heap_bytes())
                    .saturating_add(e.message.heap_bytes())
                    .saturating_add(vec_bytes(&e.fields));
                if let Some(cause) = e.cause.as_deref() {
                    total = total.saturating_add(size_of::<HostValue>());
                    stack.push(cause);
                }
                for (k, val) in &e.fields {
                    total = total.saturating_add(k.heap_bytes());
                    stack.push(val);
                }
            }
            HostValue::Failure(f) => {
                total = total
                    .saturating_add(f.kind.capacity())
                    .saturating_add(f.message.heap_bytes())
                    .saturating_add(vec_bytes(&f.suggestions));
                for s in &f.suggestions {
                    total = total.saturating_add(s.heap_bytes());
                }
            }
            HostValue::RegExp { source, flags } => {
                total = total
                    .saturating_add(source.heap_bytes())
                    .saturating_add(flags.capacity());
            }
            HostValue::Url(s) => {
                total = total.saturating_add(s.capacity());
            }
            HostValue::SearchParams(list) | HostValue::Headers(list) => {
                total = total.saturating_add(vec_bytes(list));
                for (k, val) in list {
                    total = total
                        .saturating_add(k.capacity())
                        .saturating_add(val.capacity());
                }
            }
            HostValue::Bytes(b) | HostValue::Buffer(b) => {
                total = total.saturating_add(vec_bytes(b));
            }
            HostValue::TypedArray(ta) => {
                total = total.saturating_add(shared_bytes_bytes(&ta.buf, seen_shared));
            }
        }
    }
    total
}

/// Iteratively accounts for heap allocations inside a [`Data`] value without recursing on the call
/// stack.
fn data_bytes(root: &Data) -> usize {
    let mut total = 0usize;
    let mut stack: Vec<&Data> = vec![root];
    while let Some(d) = stack.pop() {
        match d {
            Data::Null | Data::Bool(_) | Data::Number(_) | Data::FunctionMarker => {}
            Data::String(s) => {
                total = total.saturating_add(s.heap_bytes());
            }
            Data::Array(items) => {
                total = total.saturating_add(vec_bytes(items));
                for item in items {
                    stack.push(item);
                }
            }
            Data::Object(fields) => {
                total = total.saturating_add(vec_bytes(fields));
                for (k, val) in fields {
                    total = total.saturating_add(k.heap_bytes());
                    stack.push(val);
                }
            }
        }
    }
    total
}

fn settlement_bytes(s: &Settlement, seen_shared: &mut HashSet<usize>) -> usize {
    match s {
        Settlement::Undefined | Settlement::Interrupted => 0,
        Settlement::Failure(f) => f.heap_bytes(),
        Settlement::Host(settled) => {
            let mut bytes = size_of::<Settled>()
                .saturating_add(settled.label.capacity())
                .saturating_add(settled.owner.as_ref().map_or(0, String::capacity));
            match &*settled.result {
                Ok(v) | Err(v) => {
                    bytes = bytes.saturating_add(host_value_bytes(v, seen_shared));
                }
            }
            bytes
        }
        Settlement::Lost(msg, _) => msg.capacity(),
    }
}

/// Records an internal `Arc<FuncProto>` reference inside this VM when `strong_count > 1` so we
/// can distinguish VM-owned prototypes referenced by internal closures/frames from prototypes
/// shared externally (e.g. via `BootImage` or `Compiled`).
#[inline]
fn record_internal_proto(p: &Arc<FuncProto>, counts: &mut FxHashMap<usize, usize>) {
    if Arc::strong_count(p) > 1 {
        *counts.entry(arc_addr(p)).or_insert(0) += 1;
    }
}

fn record_saved_frame_protos(sf: &SavedFrame, counts: &mut FxHashMap<usize, usize>) {
    if let Some(f) = sf.frame.as_deref() {
        record_internal_proto(&f.func, counts);
    }
    for f in &sf.above {
        record_internal_proto(&f.func, counts);
    }
}

fn thrown_bytes(t: &Thrown) -> usize {
    size_of::<Thrown>().saturating_add(t.trace.as_ref().map_or(0, String::capacity))
}

fn frame_bytes(f: &Frame, seen_shared: &mut HashSet<usize>) -> usize {
    size_of::<Frame>()
        .saturating_add(f.extra.len().saturating_mul(size_of::<Value>()))
        .saturating_add(arc_slice_bytes(&f.upvals, seen_shared, false))
}

fn saved_frame_bytes(sf: &SavedFrame, seen_shared: &mut HashSet<usize>) -> usize {
    let mut bytes = size_of::<SavedFrame>()
        .saturating_add(vec_bytes(&sf.stack))
        .saturating_add(vec_bytes(&sf.handlers))
        .saturating_add(vec_bytes(&sf.above))
        .saturating_add(vec_bytes(&sf.splits));
    if let Some(f) = sf.frame.as_deref() {
        bytes = bytes.saturating_add(frame_bytes(f, seen_shared));
    }
    for f in &sf.above {
        bytes = bytes.saturating_add(frame_bytes(f, seen_shared));
    }
    bytes
}

fn gen_state_bytes(g: &GenState, seen_shared: &mut HashSet<usize>) -> usize {
    match g {
        GenState::Suspended(sf) | GenState::Running(sf) => saved_frame_bytes(sf, seen_shared),
        GenState::Done => 0,
    }
}

fn visit_bytes(v: &Visit) -> usize {
    match &v.step {
        Step::Start | Step::Array { .. } => 0,
        Step::Object { names, .. } => vec_bytes(names),
    }
}

fn obj_payload_bytes(
    o: &Obj,
    seen_shared: &mut HashSet<usize>,
    internal_protos: &mut FxHashMap<usize, usize>,
) -> usize {
    let props_bytes = o.props.heap_bytes();
    let kind_bytes = match &o.kind {
        #[cfg(feature = "labels")]
        Kind::Labeled { .. } => 0,
        Kind::Ordinary
        | Kind::Native { .. }
        | Kind::ArrayIter { .. }
        | Kind::MapIter { .. }
        | Kind::StrIter { .. }
        | Kind::Namespace(_)
        | Kind::Resolvers { .. }
        | Kind::Date(_)
        | Kind::ExoticIter { .. }
        | Kind::AsyncFromSync { .. } => 0,
        Kind::Array(items) | Kind::Arguments(items) => vec_bytes(items),
        Kind::Closure(c) => {
            record_internal_proto(&c.proto, internal_protos);
            size_of::<Closure>().saturating_add(arc_slice_bytes(&c.upvals, seen_shared, false))
        }
        Kind::Bound(b) => size_of::<(Value, Value, Vec<Value>)>().saturating_add(vec_bytes(&b.2)),
        Kind::Error(e) => e.as_deref().map_or(0, |f| {
            size_of::<Failure>()
                .saturating_add(f.message.capacity())
                .saturating_add(f.trace.as_ref().map_or(0, String::capacity))
        }),
        Kind::Promise(p) => size_of::<PromiseData>()
            .saturating_add(vec_bytes(&p.reactions))
            .saturating_add(p.thrown.as_deref().map_or(0, thrown_bytes)),
        Kind::Map(m) | Kind::Set(m) | Kind::WeakMap(m) | Kind::WeakSet(m) => {
            size_of::<OrderedMap>().saturating_add(m.heap_bytes())
        }
        Kind::Generator(g) => {
            if let GenState::Suspended(sf) | GenState::Running(sf) = g {
                record_saved_frame_protos(sf, internal_protos);
            }
            gen_state_bytes(g, seen_shared)
        }
        Kind::ListIter { items, .. } => arc_slice_bytes(items, seen_shared, false),
        Kind::HostItems(_) => size_of::<[Value; 3]>(),
        Kind::Combinator(c) => size_of::<Combinator>().saturating_add(vec_bytes(&c.values)),
        Kind::RegExp(r) => size_of::<crate::builtins::regexp::RegExpData>()
            .saturating_add(r.source.capacity())
            .saturating_add(r.flags.capacity()),
        Kind::Bytes(_) => size_of::<crate::builtins::bytes::Bytes>(),
        Kind::Storage(data) => vec_bytes(data),
        Kind::TextDecoder(d) => {
            size_of::<crate::builtins::bytes::Decoder>().saturating_add(vec_bytes(&d.queued))
        }
        Kind::IterHelper(_) => size_of::<crate::builtins::iterator::Helper>(),
        Kind::Url(u) => {
            size_of::<crate::builtins::web::UrlData>().saturating_add(u.url.as_str().len())
        }
        Kind::SearchParams(p) => {
            let mut b =
                size_of::<crate::builtins::web::Params>().saturating_add(vec_bytes(&p.list));
            for (k, v) in &p.list {
                b = b.saturating_add(k.capacity()).saturating_add(v.capacity());
            }
            b
        }
        Kind::Headers(h) => {
            let mut b =
                size_of::<crate::builtins::web::HeaderList>().saturating_add(vec_bytes(&h.list));
            for (k, v) in &h.list {
                b = b.saturating_add(k.capacity()).saturating_add(v.capacity());
            }
            b
        }
        Kind::Cross(c) => {
            let mut b = size_of::<Cross>()
                .saturating_add(vec_bytes(&c.roots))
                .saturating_add(vec_bytes(&c.crossed))
                .saturating_add(vec_bytes(&c.stack))
                .saturating_add(vec_bytes(&c.ancestors));
            for v in &c.stack {
                b = b.saturating_add(visit_bytes(v));
            }
            b
        }
        Kind::AsyncGenerator(ag) => {
            if let GenState::Suspended(sf) | GenState::Running(sf) = &ag.state {
                record_saved_frame_protos(sf, internal_protos);
            }
            size_of::<AsyncGen>()
                .saturating_add(gen_state_bytes(&ag.state, seen_shared))
                .saturating_add(deque_bytes(&ag.queue))
        }
        Kind::Accessor(_) => size_of::<Accessor>(),
        Kind::BigInt(n) => match n {
            crate::builtins::bigint::BigNum::Small(_) => 0,
            crate::builtins::bigint::BigNum::Large(b) => {
                // `num_bigint::BigInt` stores magnitude in `Vec<BigDigit>` (`u32` limbs; 4 bytes
                // per limb). Excess vector capacity is excluded.
                let bits = usize::try_from(b.bits()).unwrap_or(usize::MAX);
                let limbs = bits.div_ceil(32);
                size_of::<num_bigint::BigInt>().saturating_add(limbs.saturating_mul(4))
            }
        },
    };
    props_bytes.saturating_add(kind_bytes)
}

fn proto_body_bytes(p: &FuncProto) -> usize {
    arc_overhead()
        .saturating_add(size_of::<FuncProto>())
        .saturating_add(p.code.len().saturating_mul(size_of::<Op>()))
        .saturating_add(p.ic.0.len().saturating_mul(size_of::<AtomicU32>()))
}

fn proto_meta_bytes(m: &ProtoMeta) -> usize {
    let mut bytes = arc_overhead()
        .saturating_add(size_of::<ProtoMeta>())
        .saturating_add(m.pos.len().saturating_mul(size_of::<u32>()))
        .saturating_add(m.captures.len().saturating_mul(size_of::<Capture>()))
        .saturating_add(m.callees.len().saturating_mul(size_of::<(u32, Box<str>)>()))
        .saturating_add(m.sites.len().saturating_mul(size_of::<(u32, [u32; 2])>()));
    for (_, name) in &m.callees {
        bytes = bytes.saturating_add(name.len());
    }
    bytes
}

fn atoms_bytes(atoms: &Strings) -> usize {
    let mut bytes = vec_bytes(&atoms.bufs)
        .saturating_add(vec_bytes(&atoms.grow))
        .saturating_add(vec_bytes(&atoms.wtf))
        .saturating_add(hash_table_bytes::<(Cow<'static, str>, u32)>(
            atoms.map.capacity(),
        ))
        .saturating_add(vec_bytes(&atoms.atom_str))
        .saturating_add(vec_bytes(&atoms.atom_index));

    for buf in &atoms.bufs {
        if let Cow::Owned(s) = &buf.s {
            bytes = bytes.saturating_add(s.capacity());
        }
    }
    for g in &atoms.grow {
        bytes = bytes.saturating_add(g.capacity());
    }
    for w in &atoms.wtf {
        bytes = bytes.saturating_add(w.len().saturating_mul(size_of::<u16>()));
    }
    for k in atoms.map.keys() {
        if let Cow::Owned(s) = k {
            bytes = bytes.saturating_add(s.capacity());
        }
    }
    bytes
}

fn job_bytes(job: &Job) -> usize {
    match job {
        Job::Reaction(_, _, thrown) => thrown.as_deref().map_or(0, thrown_bytes),
        Job::Thenable { .. } => 0,
    }
}

fn loaded_code_bytes(lc: &LoadedCodeState, seen_shared: &mut HashSet<usize>) -> usize {
    let mut bytes = size_of::<LoadedCodeState>()
        .saturating_add(vec_bytes(&lc.sources))
        .saturating_add(vec_bytes(&lc.loads));
    for src in &lc.sources {
        if Arc::strong_count(src) == 1 || seen_shared.insert(arc_addr(src)) {
            bytes = bytes
                .saturating_add(arc_overhead())
                .saturating_add(size_of::<ModuleSource>())
                .saturating_add(arc_str_bytes(&src.name, seen_shared))
                .saturating_add(arc_str_bytes(&src.code, seen_shared));
        }
    }
    bytes
}

fn host_bytes(vm: &Vm, seen_shared: &mut HashSet<usize>) -> usize {
    let h = &vm.host;
    let mut bytes = vec_bytes(&h.functions)
        .saturating_add(vec_bytes(&h.calls))
        .saturating_add(vec_bytes(&h.results))
        .saturating_add(vec_bytes(&h.restarts))
        .saturating_add(vec_bytes(&h.queued))
        .saturating_add(hash_table_bytes::<(Id, Vec<crate::HostString>)>(
            h.suggestions.capacity(),
        ))
        .saturating_add(vec_bytes(&h.unhandled))
        .saturating_add(hash_table_bytes::<(String, Value)>(
            h.modules_loaded.capacity(),
        ))
        .saturating_add(hash_table_bytes::<(String, Value)>(h.namespaces.capacity()))
        .saturating_add(hash_table_bytes::<(
            crate::strings::Atom,
            (crate::Namespace, Vec<crate::HostString>),
        )>(h.host_namespaces.capacity()));

    // Shared runtime globals & module aliases (`Arc<[...]>`), deduplicated across VMs.
    if !h.globals.is_empty()
        && (Arc::strong_count(&h.globals) == 1 || seen_shared.insert(arc_slice_addr(&h.globals)))
    {
        bytes = bytes.saturating_add(arc_overhead()).saturating_add(
            h.globals
                .len()
                .saturating_mul(size_of::<(String, HostValue)>()),
        );
        for (name, val) in h.globals.iter() {
            bytes = bytes
                .saturating_add(name.capacity())
                .saturating_add(host_value_bytes(val, seen_shared));
        }
    }
    if !h.modules.is_empty()
        && (Arc::strong_count(&h.modules) == 1 || seen_shared.insert(arc_slice_addr(&h.modules)))
    {
        bytes = bytes.saturating_add(arc_overhead()).saturating_add(
            h.modules
                .len()
                .saturating_mul(size_of::<(String, String)>()),
        );
        for (spec, target) in h.modules.iter() {
            bytes = bytes
                .saturating_add(spec.capacity())
                .saturating_add(target.capacity());
        }
    }

    for entry in &h.functions {
        bytes = bytes.saturating_add(fn_entry_bytes(entry));
    }
    for call in &h.calls {
        bytes = bytes.saturating_add(in_flight_bytes(call, seen_shared));
    }
    for res in &h.results {
        bytes = bytes
            .saturating_add(res.owner.capacity())
            .saturating_add(host_value_bytes(&res.value, seen_shared));
    }
    for restart in &h.restarts {
        bytes = bytes.saturating_add(restart_bytes(restart, seen_shared));
    }
    for queued in &h.queued {
        match queued {
            Queued::Call(_, _, r, _) => {
                bytes = bytes
                    .saturating_add(size_of::<Restart>())
                    .saturating_add(restart_bytes(r, seen_shared));
            }
            Queued::Work(_, _, inf) => {
                bytes = bytes
                    .saturating_add(size_of::<InFlight>())
                    .saturating_add(in_flight_bytes(inf, seen_shared));
            }
        }
    }
    for list in h.suggestions.values() {
        bytes = bytes.saturating_add(vec_bytes(list));
        for s in list {
            bytes = bytes.saturating_add(s.heap_bytes());
        }
    }
    for k in h.modules_loaded.keys() {
        bytes = bytes.saturating_add(k.capacity());
    }
    for k in h.namespaces.keys() {
        bytes = bytes.saturating_add(k.capacity());
    }
    for (_, path) in h.host_namespaces.values() {
        bytes = bytes.saturating_add(vec_bytes(path));
        for s in path {
            bytes = bytes.saturating_add(s.heap_bytes());
        }
    }
    if h.offload.is_some() {
        bytes = bytes.saturating_add(size_of::<crate::offload::Offload>());
    }
    if h.providers.is_some() {
        bytes = bytes.saturating_add(size_of::<HostProviders>());
    }
    if let Some(extra) = h.extra.as_deref() {
        bytes = bytes.saturating_add(size_of::<HostExtra>());
        if !extra.scope_ids.is_empty()
            && (Arc::strong_count(&extra.scope_ids) == 1
                || seen_shared.insert(arc_slice_addr(&extra.scope_ids)))
        {
            bytes = bytes
                .saturating_add(arc_overhead())
                .saturating_add(extra.scope_ids.len().saturating_mul(size_of::<String>()));
            for s in extra.scope_ids.iter() {
                bytes = bytes.saturating_add(s.capacity());
            }
        }
    }
    if let Some(live) = vm.live.as_deref() {
        bytes = bytes
            .saturating_add(live.table_bytes())
            .saturating_add(crate::live_session::live_store_bytes(live.live_id));
    }
    if vm.pending_block.is_some() {
        bytes = bytes.saturating_add(size_of::<crate::host::PendingBlock>());
    }
    bytes
}

fn fn_entry_bytes(e: &FnEntry) -> usize {
    let mut b = e.label.capacity();
    if let Some(path) = &e.path {
        b = b.saturating_add(vec_bytes(path));
        for s in path {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    if let Some(owner) = &e.owner {
        b = b.saturating_add(owner.capacity());
    }
    b
}

fn in_flight_bytes(c: &InFlight, seen_shared: &mut HashSet<usize>) -> usize {
    let mut b = c
        .label
        .capacity()
        .saturating_add(vec_bytes(&c.args))
        .saturating_add(c.owner.as_ref().map_or(0, String::capacity));
    for arg in &c.args {
        b = b.saturating_add(host_value_bytes(arg, seen_shared));
    }
    if let Some(path) = &c.path {
        b = b.saturating_add(vec_bytes(path));
        for s in path {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    if let Some(raw) = &c.raw {
        b = b.saturating_add(vec_bytes(raw));
        for s in raw {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    b
}

fn restart_bytes(r: &Restart, seen_shared: &mut HashSet<usize>) -> usize {
    let mut b = r
        .label
        .capacity()
        .saturating_add(vec_bytes(&r.args))
        .saturating_add(r.owner.as_ref().map_or(0, String::capacity));
    for arg in &r.args {
        b = b.saturating_add(host_value_bytes(arg, seen_shared));
    }
    if let Some(path) = &r.path {
        b = b.saturating_add(vec_bytes(path));
        for s in path {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    if let Some(raw) = &r.raw {
        b = b.saturating_add(vec_bytes(raw));
        for s in raw {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    b
}

/// Computes a detailed approximate allocation breakdown for `vm`, deduplicating shared `Arc`
/// allocations (`Arc<ProtoMeta>`, `Arc<FuncProto>`, shared module sources, shared host
/// globals/buffers, etc.) against `seen_shared`.
pub(crate) fn measure_allocated(vm: &Vm, seen_shared: &mut HashSet<usize>) -> AllocatedBytes {
    // 1. Heap chunk slabs (owned chunks + Base::Own).
    let heap_chunks = vm.heap.chunk_slab_bytes();

    // 2. Per-object Props + Kind payloads; simultaneously record internal `Arc<FuncProto>`
    //    references from closures and suspended/running generator frames.
    let mut internal_protos: FxHashMap<usize, usize> = FxHashMap::default();
    let mut heap_payload = 0usize;
    for obj in vm.heap.owned_objs() {
        heap_payload =
            heap_payload.saturating_add(obj_payload_bytes(obj, seen_shared, &mut internal_protos));
    }

    // 3. VM execution/global/GC tables (also records internal `Arc<FuncProto>` refs on frames
    //    and coroutines).
    let mut vm_tables = vec_bytes(&vm.cells)
        .saturating_add(vec_bytes(&vm.stack))
        .saturating_add(vec_bytes(&vm.frames))
        .saturating_add(vec_bytes(&vm.spare_frames))
        .saturating_add(vec_bytes(&vm.handlers))
        .saturating_add(vec_bytes(&vm.globals))
        .saturating_add(vec_bytes(&vm.global_names))
        .saturating_add(hash_table_bytes::<(crate::strings::Atom, Value)>(
            vm.global_map.capacity(),
        ))
        .saturating_add(vec_bytes(&vm.consts))
        .saturating_add(vec_bytes(&vm.templates))
        .saturating_add(vec_bytes(&vm.template_objs))
        .saturating_add(deque_bytes(&vm.jobs))
        .saturating_add(deque_bytes(&vm.inbox))
        .saturating_add(vec_bytes(&vm.coroutines))
        .saturating_add(vec_bytes(&vm.free_coroutines))
        .saturating_add(vec_bytes(&vm.logs))
        .saturating_add(size_of::<crate::Limits>())
        .saturating_add(vec_bytes(&vm.arg_pool))
        .saturating_add(vec_bytes(&vm.concat_parts))
        .saturating_add(vec_bytes(&vm.char_strs))
        .saturating_add(arc_slice_bytes(&vm.no_upvals, seen_shared, true))
        .saturating_add(arc_str_bytes(&vm.code, seen_shared))
        .saturating_add(deque_bytes(&vm.replay))
        .saturating_add(vec_bytes(&vm.reads.table))
        .saturating_add(vec_bytes(&vm.reads.missing))
        .saturating_add(vm.heap.marks_bytes())
        .saturating_add(vm.gc.table_bytes())
        .saturating_add(vm.atoms.gc.table_bytes())
        .saturating_add(vm.bigints.heap_bytes())
        .saturating_add(vec_bytes(&vm.lazy_builtins))
        .saturating_add(vec_bytes(&vm.lends));

    for f in &vm.frames {
        record_internal_proto(&f.func, &mut internal_protos);
        vm_tables = vm_tables.saturating_add(frame_bytes(f, seen_shared));
    }
    for f in &vm.spare_frames {
        record_internal_proto(&f.func, &mut internal_protos);
        vm_tables = vm_tables.saturating_add(frame_bytes(f, seen_shared));
    }
    for t in &vm.templates {
        vm_tables = vm_tables
            .saturating_add(vec_bytes(&t.cooked))
            .saturating_add(vec_bytes(&t.raw));
    }
    for job in &vm.jobs {
        vm_tables = vm_tables.saturating_add(job_bytes(job));
    }
    for (_, settlement) in &vm.inbox {
        vm_tables = vm_tables.saturating_add(settlement_bytes(settlement, seen_shared));
    }
    for c in &vm.coroutines {
        if let Some(sf) = c.saved.as_deref() {
            record_saved_frame_protos(sf, &mut internal_protos);
            vm_tables = vm_tables.saturating_add(saved_frame_bytes(sf, seen_shared));
        }
    }
    for line in &vm.logs {
        vm_tables = vm_tables.saturating_add(line.capacity());
    }
    // The run's labels: their sets, the frames running in label mode and the built-ins' classes (`label_vm.rs`).
    #[cfg(feature = "labels")]
    {
        vm_tables = vm_tables.saturating_add(vm.label_state_bytes());
    }
    if let Some((_, msg)) = &vm.fatal {
        vm_tables = vm_tables.saturating_add(msg.capacity());
    }
    if let Some(data) = &vm.result_data {
        vm_tables = vm_tables.saturating_add(data_bytes(data));
    }
    for v in &vm.arg_pool {
        vm_tables = vm_tables.saturating_add(vec_bytes(v));
    }
    if let Some(t) = vm.thrown.as_deref() {
        vm_tables = vm_tables
            .saturating_add(size_of::<(Value, Thrown)>())
            .saturating_add(t.1.trace.as_ref().map_or(0, String::capacity));
    }
    if let Some(req) = &vm.convert_req {
        let req_bytes = match req {
            ConvertRequest::One(_, _) => 0,
            ConvertRequest::List(vals, hints, _) => {
                vec_bytes(vals).saturating_add(vec_bytes(hints))
            }
            ConvertRequest::Read(pairs) => vec_bytes(pairs),
        };
        vm_tables = vm_tables.saturating_add(req_bytes);
    }
    for (_, sb) in &vm.lends {
        vm_tables = vm_tables.saturating_add(shared_bytes_bytes(sb, seen_shared));
    }
    if vm.heap_meter.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::heap::HeapMeter>());
    }
    if vm.cpu.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::cpu::CpuMeter>());
    }
    if vm.slice.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::cpu::Slice>());
    }
    if let Some(c) = vm.console.as_deref() {
        vm_tables = vm_tables
            .saturating_add(size_of::<crate::builtins::object::ConsoleState>())
            .saturating_add(vec_bytes(&c.counts))
            .saturating_add(vec_bytes(&c.timers))
            .saturating_add(c.indent.capacity());
        for (s, _) in &c.counts {
            vm_tables = vm_tables.saturating_add(s.capacity());
        }
        for (s, _) in &c.timers {
            vm_tables = vm_tables.saturating_add(s.capacity());
        }
    }
    if vm.session.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::session::SessionState>());
    }
    if let Some(lc) = vm.loaded_code.as_deref() {
        vm_tables = vm_tables.saturating_add(loaded_code_bytes(lc, seen_shared));
    }
    if let Ok(oids) = vm.object_ids.try_borrow()
        && let Some(oids) = oids.as_deref()
    {
        vm_tables = vm_tables.saturating_add(oids.table_bytes());
    }
    if let Some(rg) = vm.resolved_globals.as_deref() {
        vm_tables = vm_tables
            .saturating_add(size_of::<FxHashSet<crate::strings::Atom>>())
            .saturating_add(hash_table_bytes::<crate::strings::Atom>(rg.capacity()));
    }

    // 4. Prototypes (`protos_owned` vs `protos_shared`), using internal refcounts so closures
    //    inside this VM do not cause owned `Arc<FuncProto>` to be misclassified as shared.
    for p in &vm.protos {
        record_internal_proto(p, &mut internal_protos);
    }
    record_internal_proto(&vm.native_proto, &mut internal_protos);

    // Pre-pass: count internal `Arc<ProtoMeta>` refs held by distinct VM-owned `FuncProto`s.
    let mut seen_proto_pass: FxHashSet<usize> = FxHashSet::default();
    let mut internal_metas: FxHashMap<usize, usize> = FxHashMap::default();
    for p in vm.protos.iter().chain(std::iter::once(&vm.native_proto)) {
        let p_addr = arc_addr(p);
        if !seen_proto_pass.insert(p_addr) {
            continue;
        }
        let p_shared = Arc::strong_count(p) > internal_protos.get(&p_addr).copied().unwrap_or(1);
        if !p_shared && Arc::strong_count(&p.meta) > 1 {
            *internal_metas.entry(arc_addr(&p.meta)).or_insert(0) += 1;
        }
    }

    let mut protos_owned = vec_bytes(&vm.protos);
    let mut protos_shared = 0usize;
    let mut seen_local_protos: FxHashSet<usize> = FxHashSet::default();
    let mut seen_local_metas: FxHashSet<usize> = FxHashSet::default();

    for p in vm.protos.iter().chain(std::iter::once(&vm.native_proto)) {
        let p_addr = arc_addr(p);
        let p_shared = Arc::strong_count(p) > internal_protos.get(&p_addr).copied().unwrap_or(1);
        if p_shared {
            if seen_shared.insert(p_addr) {
                protos_shared = protos_shared.saturating_add(proto_body_bytes(p));
                let m_addr = arc_addr(&p.meta);
                if seen_shared.insert(m_addr) {
                    protos_shared = protos_shared.saturating_add(proto_meta_bytes(&p.meta));
                }
            }
        } else if seen_local_protos.insert(p_addr) {
            protos_owned = protos_owned.saturating_add(proto_body_bytes(p));
            let m_addr = arc_addr(&p.meta);
            let m_shared =
                Arc::strong_count(&p.meta) > internal_metas.get(&m_addr).copied().unwrap_or(1);
            if m_shared {
                if seen_shared.insert(m_addr) {
                    protos_shared = protos_shared.saturating_add(proto_meta_bytes(&p.meta));
                }
            } else if seen_local_metas.insert(m_addr) {
                protos_owned = protos_owned.saturating_add(proto_meta_bytes(&p.meta));
            }
        }
    }

    // 5. String and atom interner arenas.
    let atoms = atoms_bytes(&vm.atoms);

    // 6. Host tables + shared host globals/modules + live-session roots and thread-local data.
    let host = host_bytes(vm, seen_shared);

    AllocatedBytes {
        heap_chunks,
        heap_payload,
        protos_owned,
        protos_shared,
        atoms,
        vm_tables,
        host,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::mem::size_of;

    use super::*;
    use crate::{CompiledModule, Extension, HostValue, ProgramOptions, Runtime, Val};

    struct BootExt(Vec<CompiledModule>);

    impl Extension for BootExt {
        fn boot_modules(&self) -> Vec<CompiledModule> {
            self.0.clone()
        }
    }

    #[test]
    fn fresh_vm_breakdown_is_nonzero_and_consistent() {
        let rt = Runtime::make();
        let session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let b = session.allocated_bytes();
        assert_eq!(
            b.total(),
            b.heap_chunks
                + b.heap_payload
                + b.protos_owned
                + b.protos_shared
                + b.atoms
                + b.vm_tables
                + b.host
        );
        assert!(b.total() > 0);
        // Fresh heap starts with a 34-slot initial chunk (plus outer Vec<Vec<Obj>>).
        assert!(
            b.heap_chunks >= 34 * size_of::<Obj>(),
            "expected heap_chunks >= initial chunk, got {}",
            b.heap_chunks
        );
        assert!(b.protos_owned > 0);
        assert!(b.atoms > 0);
        assert!(b.vm_tables > 0);
        assert!(b.host > 0);

        // Durable Session also reports non-zero breakdown.
        let (durable, outcome) =
            rt.session("return { ping() { return 1; } };", &ProgramOptions::new());
        assert!(outcome.result.is_ok());
        let db = durable.allocated_bytes();
        assert!(db.total() > 0);
        assert!(db.heap_chunks >= 34 * size_of::<Obj>());
        assert!(db.protos_owned > 0);
        assert!(db.atoms > 0);
        assert!(db.vm_tables > 0);

        // AddAssign sums all fields cleanly.
        let mut sum = b;
        sum += db;
        assert_eq!(sum.heap_chunks, b.heap_chunks + db.heap_chunks);
        assert_eq!(sum.heap_payload, b.heap_payload + db.heap_payload);
        assert_eq!(sum.protos_owned, b.protos_owned + db.protos_owned);
        assert_eq!(sum.protos_shared, b.protos_shared + db.protos_shared);
        assert_eq!(sum.atoms, b.atoms + db.atoms);
        assert_eq!(sum.vm_tables, b.vm_tables + db.vm_tables);
        assert_eq!(sum.host, b.host + db.host);
        assert_eq!(sum.total(), b.total() + db.total());
    }

    #[test]
    fn failed_session_without_active_vm_reports_zero_allocated_bytes() {
        let rt = Runtime::make();
        let (failed_session, outcome) = rt.session("function (", &ProgramOptions::new());
        assert!(outcome.result.is_err());
        assert_eq!(failed_session.allocated_bytes(), AllocatedBytes::default());
        assert_eq!(failed_session.allocated_bytes().total(), 0);
    }

    #[test]
    fn spike_grows_heap_chunks_and_full_gc_shrinks_chunks_and_tables() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let baseline = session.allocated_bytes();

        // Allocate > 20,000 transient objects (20+ 80 KiB chunks) plus strings and map payloads.
        session
            .enter(|ctx| {
                ctx.eval_module(
                    r#"
                    const tmp = [];
                    for (let i = 0; i < 20000; i++) {
                        tmp.push({ a: i, b: "str_" + i });
                    }
                    return tmp.length;
                    "#,
                    "spike.js",
                )
                .expect("spike eval");
            })
            .expect("enter spike");

        let spiked = session.allocated_bytes();
        assert!(
            spiked.heap_chunks >= 20 * crate::collector::HEAP_CHUNK * size_of::<Obj>(),
            "expected multi-chunk spike (>= 20 chunks), got {}",
            spiked.heap_chunks
        );
        assert!(spiked.heap_chunks > baseline.heap_chunks);
        assert!(spiked.total() > baseline.total());

        // Full GC trims trailing chunks and shrinks auxiliary mark/free vectors.
        session.collect_garbage();
        // Run a second full GC in case retired short-string arena drops on the next cycle.
        session.collect_garbage();

        let after_gc = session.allocated_bytes();
        assert!(
            after_gc.heap_chunks < spiked.heap_chunks,
            "expected heap_chunks to drop after full GC ({} < {})",
            after_gc.heap_chunks,
            spiked.heap_chunks
        );
        assert!(
            after_gc.heap_chunks <= 2 * crate::collector::HEAP_CHUNK * size_of::<Obj>(),
            "expected at most 2 chunks after full GC, got {}",
            after_gc.heap_chunks
        );
        assert!(
            after_gc.vm_tables < spiked.vm_tables || after_gc.total() < spiked.total(),
            "expected tables/total to drop after full GC: before={spiked:?}, after={after_gc:?}"
        );
        // Verify heap_bytes() still works and stays deterministic/low after GC.
        assert!(session.heap_bytes() < after_gc.heap_chunks);
    }

    #[test]
    fn shared_compiled_module_dedups_proto_meta_across_vms() {
        let rt = Runtime::make();
        let module = rt
            .compile_module(
                r#"
                function compute(a, b, c) {
                    const obj = { x: a + b, y: b * c, z: a - c };
                    return obj.x + obj.y + obj.z;
                }
                function makeClosures(n) {
                    const out = [];
                    for (let i = 0; i < n; i++) {
                        let captured = i;
                        out.push(() => compute(captured, i, 2));
                    }
                    return out;
                }
                return { compute, makeClosures };
                "#,
                "shared_mod.js",
            )
            .expect("compile_module");

        let mut vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm1");
        let mut vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm2");

        // Load the same CompiledModule into both VMs and keep closures alive inside vm1 so
        // internal `Arc<FuncProto>` refcounts are > 1 on vm1's rebased protos.
        let r1 = vm1
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm1");
                let mk = ctx.get(api, "makeClosures").expect("get");
                let closures = ctx.call(mk, api, &[Val::num(8.0)]).expect("call");
                ctx.set_global("__closures", closures).expect("set_global");
                ctx.root(api).expect("root")
            })
            .expect("enter vm1");
        let r2 = vm2
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm2");
                ctx.root(api).expect("root")
            })
            .expect("enter vm2");

        let mut seen = HashSet::new();
        let b1 = vm1.allocated_bytes_dedup(&mut seen);
        let b2 = vm2.allocated_bytes_dedup(&mut seen);

        assert!(
            b1.protos_shared > 0,
            "vm1 should count shared Arc<ProtoMeta>, got {b1:?}"
        );
        assert_eq!(
            b2.protos_shared, 0,
            "vm2 must not double-count shared Arc<ProtoMeta>, got {b2:?}"
        );
        // Both VMs still own their own rebased FuncProto code/ic, heap chunks, and atoms.
        assert!(b1.protos_owned > 0);
        assert!(b2.protos_owned > 0);
        assert!(b1.heap_chunks > 0);
        assert!(b2.heap_chunks > 0);
        assert!(b1.atoms > 0);
        assert!(b2.atoms > 0);
        // Closures kept inside vm1 must NOT misclassify vm1's owned FuncProtos as shared.
        assert_eq!(
            b1.protos_owned, b2.protos_owned,
            "both VMs rebased the same module and must have identical protos_owned"
        );

        // Without dedup, vm2 independently reports the same shared bytes as vm1.
        let b2_solo = vm2.allocated_bytes();
        assert_eq!(b2_solo.protos_shared, b1.protos_shared);

        vm1.unroot(&[r1]);
        vm2.unroot(&[r2]);
    }

    #[test]
    fn shared_boot_image_dedups_func_proto_and_meta_across_vms() {
        let base_rt = Runtime::make();
        let boot_mod = base_rt
            .compile_module(
                r#"
                function bootHelper(items) {
                    let sum = 0;
                    for (let i = 0; i < items.length; i++) {
                        sum += items[i].value * 2 + 1;
                    }
                    return sum;
                }
                function bootTransform(x, y) {
                    return { sum: x + y, prod: x * y, diff: x - y };
                }
                return { bootHelper, bootTransform };
                "#,
                "boot_lib.js",
            )
            .expect("compile boot module");

        let rt = Runtime::make().extension(BootExt(vec![boot_mod]));

        let vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("boot vm1");
        let vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("boot vm2");

        let mut seen = HashSet::new();
        let b1 = vm1.allocated_bytes_dedup(&mut seen);
        let b2 = vm2.allocated_bytes_dedup(&mut seen);

        // BootImage shares Arc<FuncProto> (code + ic + FuncProto) AND Arc<ProtoMeta> across VMs.
        assert!(
            b1.protos_shared > size_of::<FuncProto>() + size_of::<ProtoMeta>(),
            "vm1 should account for shared BootImage Arc<FuncProto> + Arc<ProtoMeta>: {b1:?}"
        );
        assert_eq!(
            b2.protos_shared, 0,
            "vm2 must report 0 protos_shared after vm1 populated seen_shared: {b2:?}"
        );
        assert!(b1.protos_owned > 0);
        assert!(b2.protos_owned > 0);
        assert!(b1.heap_chunks > 0);
        assert!(b2.heap_chunks > 0);
        assert!(b1.atoms > 0);
        assert!(b2.atoms > 0);

        // Also verify Session::allocated_bytes_dedup on the same BootImage runtime.
        let (s1, out1) = rt.session(
            "return { ok() { return bootTransform(2, 3); } };",
            &ProgramOptions::new(),
        );
        assert!(out1.result.is_ok());
        let sb1 = s1.allocated_bytes_dedup(&mut seen);
        assert_eq!(
            sb1.protos_shared, 0,
            "Session sharing the same BootImage must also report 0 protos_shared: {sb1:?}"
        );
    }

    #[test]
    fn host_and_payload_accounting_tracks_local_fns_and_typed_arrays() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let before = session.allocated_bytes();

        // Register a typed host value and several local_fn closures plus a 16 KiB Uint8Array.
        session.set_data([0u64; 128]); // 1024 bytes boxed in LIVE_STORES
        let root = session
            .enter(|ctx| {
                let mut fns = Vec::new();
                for i in 0..16u64 {
                    let payload = [i; 16]; // 128-byte captured closure state
                    let f = ctx
                        .local_fn("cb", move |_, _| Ok(Val::num(payload[0] as f64)))
                        .expect("local_fn");
                    fns.push(f);
                }
                let arr = ctx.array(&fns);
                let buf = ctx
                    .eval_module("return new Uint8Array(16384);", "buf.js")
                    .expect("buf");
                let pair = ctx.array(&[arr, buf]);
                ctx.root(pair).expect("root")
            })
            .expect("enter");

        let after = session.allocated_bytes();
        assert!(
            after.host >= before.host + 1024 + 16 * 128,
            "expected host bytes to grow by set_data + local_fn closures: before={}, after={}",
            before.host,
            after.host
        );
        assert!(
            after.heap_payload >= before.heap_payload + 16384,
            "expected heap_payload to include 16 KiB Uint8Array storage: before={}, after={}",
            before.heap_payload,
            after.heap_payload
        );

        // Unroot and collect: local_fn closures and Uint8Array storage must be reclaimed.
        session.unroot(&[root]);
        session.collect_garbage();
        let reclaimed = session.allocated_bytes();
        assert!(
            reclaimed.heap_payload < after.heap_payload,
            "expected heap_payload to drop after reclaiming Uint8Array: after={}, reclaimed={}",
            after.heap_payload,
            reclaimed.heap_payload
        );
        assert!(
            reclaimed.host < after.host,
            "expected host bytes to drop after reclaiming local_fn closures: after={}, reclaimed={}",
            after.host,
            reclaimed.host
        );
    }

    #[test]
    fn host_value_bytes_payload_accounted_in_host_globals() {
        let rt_plain = Runtime::make();
        let plain = rt_plain
            .live_session("undefined;", &ProgramOptions::new())
            .expect("plain");
        let plain_host = plain.allocated_bytes().host;

        let rt_bytes = Runtime::make()
            .globals(|_| vec![("blob".to_owned(), HostValue::Bytes(vec![0xAB; 32 * 1024]))]);
        let s_bytes = rt_bytes
            .live_session("undefined;", &ProgramOptions::new())
            .expect("bytes session");
        let with_blob = s_bytes.allocated_bytes().host;
        assert!(
            with_blob >= plain_host + 32 * 1024,
            "expected host bytes to include 32 KiB HostValue::Bytes global: plain={plain_host}, with_blob={with_blob}"
        );
    }

    #[test]
    fn heap_payload_accounts_for_collections_regexp_web_and_bigint() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let baseline = session.allocated_bytes();
        let root = session
            .enter(|ctx| {
                let v = ctx
                    .eval_module(
                        r#"
                        const m = new Map();
                        const s = new Set();
                        for (let i = 0; i < 64; i++) {
                            m.set("k" + i, i * 2);
                            s.add("v" + i);
                        }
                        const re = new RegExp("hello_[0-9]+_world", "gi");
                        const u = new URL("https://example.com/path/to/resource?a=1&b=2&c=3");
                        const h = new Headers([["content-type", "application/json"], ["x-custom", "value"]]);
                        const big = BigInt("0x" + "ff".repeat(64));
                        const err = new Error("something went wrong with details");
                        const bound = (function(a, b, c) { return a + b + c; }).bind(null, 1, 2, 3);
                        return { m, s, re, u, h, big, err, bound };
                        "#,
                        "payloads.js",
                    )
                    .expect("eval payloads");
                ctx.root(v).expect("root")
            })
            .expect("enter payloads");

        let loaded = session.allocated_bytes();
        assert!(loaded.heap_payload > baseline.heap_payload + 2048);
        assert!(loaded.total() > baseline.total());
        session.unroot(&[root]);
    }
}
