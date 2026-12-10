//! Heap objects, property storage and the atom interner.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::DiagnosticKind;
use crate::bytecode::FuncProto;
pub use crate::strings::{
    Atom, SYM_ASYNC_ITERATOR, SYM_ITERATOR, SYM_LAST, SYM_TO_PRIMITIVE, SYM_TO_STRING_TAG,
};
use crate::value::{Id, Slot, Value};
use crate::vm::{NativeFn, SavedFrame};

pub const ENUMERABLE: u8 = 1;
pub const WRITABLE: u8 = 2;
pub const DEFAULT_FLAGS: u8 = ENUMERABLE | WRITABLE;
pub const HIDDEN: u8 = WRITABLE;
/// Not configurable, so `delete` refuses it: the reference's frozen built-in constants and prototypes.
pub const FIXED: u8 = 4;
/// An accessor property: its value is a `Kind::Accessor` object holding the getter and the setter. Its `WRITABLE`
/// bit means nothing.
pub const ACCESSOR: u8 = 8;
/// An error's `stack` not read yet: its value is its `    at` lines, and its header is added at its first read (see
/// `stack.rs`).
pub const PENDING_STACK: u8 = 16;

/// One property: 16 bytes, its value packed in a word as on the stack.
#[derive(Clone)]
pub struct Prop {
    value: Slot,
    pub key: Atom,
    pub flags: u8,
}

impl Prop {
    #[inline(always)]
    pub fn new(key: Atom, value: Value, flags: u8) -> Prop {
        Prop {
            value: Slot::pack(value),
            key,
            flags,
        }
    }

    #[inline(always)]
    pub fn value(&self) -> Value {
        self.value.get()
    }

    #[inline(always)]
    pub fn slot(&self) -> Slot {
        self.value
    }

    #[inline(always)]
    pub fn set_value(&mut self, value: Value) {
        self.value = Slot::pack(value);
    }

    #[inline(always)]
    pub fn set_slot(&mut self, value: Slot) {
        self.value = value;
    }
}

/// An object's properties in insertion order: its own vector, a static slice of the fresh
/// runtime's image (`builtins::image`), or an `Arc<[Prop]>` frozen into a cached `BootImage`.
/// Shared variants are read in place until the first write (`DerefMut`, `own`) copies them, so
/// a run pays only for the built-ins or boot objects it changes.
#[derive(Clone)]
pub enum Items {
    Shared(&'static [Prop]),
    Boot(Arc<[Prop]>),
    Own(Vec<Prop>),
}

impl Default for Items {
    fn default() -> Self {
        Items::Own(Vec::new())
    }
}

impl Items {
    /// The properties as the object's own vector, copied from shared storage first if needed.
    #[inline]
    pub fn own(&mut self) -> &mut Vec<Prop> {
        match self {
            Items::Own(_) => {}
            Items::Shared(shared) => *self = Items::Own(shared.to_vec()),
            Items::Boot(boot) => *self = Items::Own(boot.to_vec()),
        }
        match self {
            Items::Own(items) => items,
            Items::Shared(_) | Items::Boot(_) => unreachable!("made its own above"),
        }
    }

    /// Materializes `Items::Own` with room for at least `extra` additional properties in a single
    /// allocation when copying from `Items::Shared` or `Items::Boot`.
    #[inline]
    fn own_with_extra(&mut self, extra: usize) {
        let shared = match self {
            Items::Own(items) => {
                if items.capacity() == 0 {
                    items.reserve_exact(extra);
                }
                return;
            }
            Items::Shared(shared) => *shared,
            Items::Boot(boot) => &boot[..],
        };
        let mut owned = Vec::with_capacity(shared.len() + extra);
        owned.extend_from_slice(shared);
        *self = Items::Own(owned);
    }

    fn capacity(&self) -> usize {
        match self {
            Items::Own(items) => items.capacity(),
            Items::Shared(_) | Items::Boot(_) => 0,
        }
    }
}

impl std::ops::Deref for Items {
    type Target = [Prop];

    #[inline(always)]
    fn deref(&self) -> &[Prop] {
        match self {
            Items::Own(items) => items,
            Items::Shared(items) => items,
            Items::Boot(items) => items,
        }
    }
}

impl std::ops::DerefMut for Items {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Prop] {
        self.own()
    }
}

impl<'a> IntoIterator for &'a Items {
    type Item = &'a Prop;
    type IntoIter = std::slice::Iter<'a, Prop>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Insertion-ordered properties; small objects scan linearly, larger ones keep a hash index.
#[derive(Default, Clone)]
pub struct Props {
    pub items: Items,
    index: Option<Arc<FxHashMap<Atom, u32>>>,
}

const INDEX_THRESHOLD: usize = 12;

impl Props {
    pub fn from_items(items: Vec<Prop>) -> Self {
        let mut props = Props::default();
        for p in items {
            props.push_new(p.key, p.value(), p.flags);
        }
        props
    }

    /// Room for exactly `n` properties, for an object whose count is known as it is made.
    #[inline]
    pub fn reserve_exact(&mut self, n: usize) {
        self.items.own().reserve_exact(n);
    }

    /// Fast path for defining a default-flags property on small pre-sized objects.
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn define_field(&mut self, key: Atom, value: Value) {
        if self.index.is_none()
            && let Items::Own(items) = &mut self.items
            && items.len() < INDEX_THRESHOLD
            && items.len() < items.capacity()
        {
            for p in items.iter_mut() {
                if p.key == key {
                    p.set_value(value);
                    p.flags = DEFAULT_FLAGS;
                    return;
                }
            }
            items.push(Prop::new(key, value, DEFAULT_FLAGS));
            return;
        }
        match self.find(key) {
            Some(i) => {
                self.items[i].set_value(value);
                self.items[i].flags = DEFAULT_FLAGS;
            }
            None => self.push_new(key, value, DEFAULT_FLAGS),
        }
    }

    /// These properties, read in place from the image's object they are of.
    pub(crate) fn shared(&'static self) -> Props {
        Props {
            items: Items::Shared(&self.items),
            index: self.index.clone(),
        }
    }

    /// Freezes owned property storage into an immutable `Arc<[Prop]>` for copy-on-write sharing
    /// in a cached `BootImage`, leaving empty lists as `Items::Own(Vec::new())` and preserving
    /// `Items::Shared` for untouched built-in properties.
    pub(crate) fn freeze_boot(&self) -> Props {
        let items = match &self.items {
            Items::Shared(shared) => Items::Shared(shared),
            Items::Boot(boot) => Items::Boot(boot.clone()),
            Items::Own(items) if items.is_empty() => Items::Own(Vec::new()),
            Items::Own(items) => Items::Boot(Arc::from(items.as_slice())),
        };
        Props {
            items,
            index: self.index.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn index_ptr(&self) -> Option<usize> {
        self.index.as_ref().map(|m| Arc::as_ptr(m) as usize)
    }

    #[inline]
    pub fn find(&self, key: Atom) -> Option<usize> {
        if let Some(idx) = &self.index {
            return idx.get(&key).map(|i| *i as usize);
        }
        self.items.iter().position(|p| p.key == key)
    }

    #[inline]
    pub fn get(&self, key: Atom) -> Option<Value> {
        self.find(key).map(|i| self.items[i].value())
    }

    pub fn insert(&mut self, key: Atom, value: Value, flags: u8) {
        if let Some(i) = self.find(key) {
            self.items[i].set_value(value);
            return;
        }
        self.push_new(key, value, flags);
    }

    /// Appends a key known to be absent.
    pub fn push_new(&mut self, key: Atom, value: Value, flags: u8) {
        let i = self.items.len();
        // The first allocation holds two properties, not the four a vector starts with: most objects are small.
        if self.items.capacity() == 0 {
            self.items.own_with_extra(i.max(2));
        }
        self.items.own().push(Prop::new(key, value, flags));
        if let Some(idx) = &mut self.index {
            Arc::make_mut(idx).insert(key, i as u32);
        } else if self.items.len() > INDEX_THRESHOLD {
            let map = self
                .items
                .iter()
                .enumerate()
                .map(|(i, p)| (p.key, i as u32))
                .collect();
            self.index = Some(Arc::new(map));
        }
    }

    /// Puts a key known to be absent just before `before`, or last without it.
    pub fn insert_before(&mut self, before: Atom, key: Atom, value: Value, flags: u8) {
        let Some(i) = self.find(before) else {
            return self.push_new(key, value, flags);
        };
        self.items.own().insert(i, Prop::new(key, value, flags));
        if self.index.is_some() || self.items.len() > INDEX_THRESHOLD {
            let map = self
                .items
                .iter()
                .enumerate()
                .map(|(i, p)| (p.key, i as u32))
                .collect();
            self.index = Some(Arc::new(map));
        }
    }

    pub fn remove(&mut self, key: Atom) -> bool {
        let Some(i) = self.find(key) else {
            return false;
        };
        self.items.own().remove(i);
        if self.index.is_some() {
            let map = self
                .items
                .iter()
                .enumerate()
                .map(|(i, p)| (p.key, i as u32))
                .collect();
            self.index = Some(Arc::new(map));
        }
        true
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.items.capacity()
    }

    /// The property `key`, data or accessor.
    #[inline]
    pub fn prop(&self, key: Atom) -> Option<&Prop> {
        self.find(key).map(|i| &self.items[i])
    }

    /// Heap bytes backing these properties (`Items::Own`, deduplicated `Items::Boot`, and
    /// deduplicated `Props::index`).
    pub(crate) fn heap_bytes(&self, seen_shared: &mut std::collections::HashSet<usize>) -> usize {
        let items_bytes = match &self.items {
            Items::Shared(_) => 0,
            Items::Boot(items) => crate::mem_stats::arc_slice_bytes(items, seen_shared, true),
            Items::Own(items) => crate::mem_stats::vec_bytes(items),
        };
        let index_bytes = self.index.as_ref().map_or(0, |map| {
            if Arc::strong_count(map) == 1 || seen_shared.insert(Arc::as_ptr(map) as usize) {
                let table = crate::mem_stats::hash_table_bytes::<(Atom, u32)>(map.capacity());
                crate::mem_stats::arc_overhead()
                    .saturating_add(std::mem::size_of::<FxHashMap<Atom, u32>>())
                    .saturating_add(table)
            } else {
                0
            }
        });
        items_bytes.saturating_add(index_bytes)
    }
}

/// An accessor property's halves: a function, or undefined for a missing half. A native half is the companion of a
/// built-in's accessor (see `builtins::accessors`); anything else callable is a program function, which only program
/// code may call.
#[derive(Clone, Copy, Debug)]
pub struct Accessor {
    pub get: Value,
    pub set: Value,
}

/// A path into a host namespace among the globals, as a small heap object: the path it was read from (`parent`) and
/// the name read (`name`); a namespace global itself has no parent, and its name is the global's label. Each read makes
/// a new one, as the reference's `HostNamespace` does; its whole path and label are built only when a call or a
/// message needs them (`Vm::ns_path`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NsPath {
    pub parent: u32,
    pub name: crate::strings::Atom,
}

impl NsPath {
    /// The `parent` of a namespace global.
    pub const ROOT: u32 = u32::MAX;

    pub fn is_root(&self) -> bool {
        self.parent == Self::ROOT
    }
}

/// A namespace path spelled out: the global it is under, by its label's atom, and the names below it.
pub struct NsRef {
    pub root: crate::strings::Atom,
    pub keys: Vec<crate::HostString>,
}

/// Appends `.key`, or `["key"]` when the key is not an identifier, to a label, as the reference's `member` writes it
/// (`JSON.stringify` escapes an unpaired surrogate, so a label is always well formed).
pub fn push_member(out: &mut String, key: &crate::HostString) {
    let ident = key.as_str().filter(|k| {
        let mut chars = k.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    });
    match ident {
        Some(k) => {
            out.push('.');
            out.push_str(k);
        }
        None => {
            out.push('[');
            out.push_str(&crate::Data::String(key.clone()).to_json_string());
            out.push(']');
        }
    }
}

/// A failure the interpreter or host raised, kept on the error object so a rethrow reports the same diagnostic.
#[derive(Clone, Debug)]
pub struct Failure {
    pub kind: DiagnosticKind,
    pub message: String,
    /// Source offset of the instruction that raised it, filled in when first thrown.
    pub offset: Option<u32>,
    /// Loaded module source index `offset` belongs to (`0` = `Vm::code`).
    pub source: u32,
    /// The part of the raising member expression the offset is taken from when it is filled in.
    pub site: crate::bytecode::Site,
    /// A host's failure (`Failure`, the reference's `HostFailure`): whatever its kind's name, uncaught it fails as an
    /// `Error` with its message, its kind kept.
    pub host: bool,
    /// The program's stack where it was first thrown, as `stack` lines; its first line is `offset`.
    pub trace: Option<String>,
}

/// Where the run first saw a value thrown, and the program's stack there as `stack` lines (the reference's `Throw`
/// node and trace): a value that is not an Error has no `stack` of its own to say it.
#[derive(Clone, Debug, Default)]
pub struct Thrown {
    pub offset: Option<u32>,
    pub source: u32,
    pub trace: Option<String>,
}

#[derive(Clone)]
pub struct Closure {
    pub proto: Arc<FuncProto>,
    pub upvals: Arc<[u32]>,
    pub this: Value,
    /// [[HomeObject]]: the object a method was defined on, which `super` reads from; undefined for others.
    pub home: Value,
    /// A class constructor's instance field initializer, once its class has one; for a function of built-in code
    /// (`Array.fromAsync`'s), the source offset of the program's call of it.
    pub fields: Value,
}

#[derive(Clone)]
pub enum PromiseState {
    Pending,
    Fulfilled(Value),
    Rejected(Value),
}

pub struct PromiseData {
    pub state: PromiseState,
    pub reactions: Vec<crate::vm::Reaction>,
    /// Where the program made it (the call of the built-in, the `new Promise`): a reason it rejects with, not located
    /// yet, is thrown there (the reference's `Resolving.site`).
    pub site: Option<crate::bytecode::CallSite>,
    /// Where its rejection reason was thrown, once it is rejected.
    pub thrown: Option<Box<Thrown>>,
}

/// Key for Map and Set under SameValueZero; strings compare by their interned atom.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MapKey {
    Undef,
    Null,
    Bool(bool),
    Num(u64),
    Str(Atom),
    Obj(Id),
    Sym(u32),
    Token(u64),
}

/// One word per key. A number's bits fold their high half into the low half: an integer's double has its low
/// mantissa bits all zero, and those are the bits the Fx hash puts in the table's tag, which then matches in every
/// slot of a probed group.
impl std::hash::Hash for MapKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (tag, x) = match *self {
            MapKey::Undef => (0u64, 0),
            MapKey::Null => (1, 0),
            MapKey::Bool(b) => (2, b as u64),
            MapKey::Num(n) => (3, n ^ (n >> 32)),
            MapKey::Str(a) => (4, a as u64),
            MapKey::Obj(id) => (5, id as u64),
            MapKey::Sym(s) => (6, s as u64),
            MapKey::Token(t) => (7, t ^ (t >> 32)),
        };
        state.write_u64(x ^ (tag << 61));
    }
}

/// Insertion-ordered hash map. Each entry has a logical position, numbered in insertion order and never reused, and
/// iterators hold logical positions, so they stay valid across deletes, inserts, `clear()` and compaction.
/// A delete leaves a tombstone (`None`); once tombstones outnumber live entries they are dropped.
#[derive(Clone, Default)]
pub struct OrderedMap {
    entries: Vec<Option<(Value, Value)>>,
    /// While `sparse` is `None`, entry `i` is at logical position `base + i`.
    base: u64,
    sparse: Option<Sparse>,
    /// Key to slot in `entries`, plus `shift` (wrapping), so dropping entries off the front leaves it as it is.
    index: FxHashMap<MapKey, u32>,
    shift: u32,
    pub live: usize,
}

/// The logical positions of a map whose compaction left gaps between them.
#[derive(Clone)]
struct Sparse {
    /// One per entry, increasing.
    positions: Vec<u64>,
    /// The position the next inserted entry gets.
    next: u64,
}

impl OrderedMap {
    /// A map with these live entries at these logical positions and the position the next insert gets, as a
    /// snapshot saved it, or `None` if the positions don't increase below `end`.
    pub fn restore(end: u64, entries: Vec<(u64, Value, Value)>, keys: Vec<MapKey>) -> Option<Self> {
        if !entries.windows(2).all(|w| w[0].0 < w[1].0)
            || entries.last().is_some_and(|e| e.0 >= end)
        {
            return None;
        }
        let positions = entries.iter().map(|e| e.0).collect();
        let mut map = OrderedMap {
            index: keys.into_iter().zip(0..).collect(),
            live: entries.len(),
            entries: entries.into_iter().map(|e| Some((e.1, e.2))).collect(),
            ..OrderedMap::default()
        };
        map.place(positions, end);
        Some(map)
    }

    /// The storage, deleted entries included, for tracing it a range at a time. A delete may compact it; the collector
    /// traces a map whole before any write to it, so a range never shifts under it.
    pub fn slots(&self) -> &[Option<(Value, Value)>] {
        &self.entries
    }

    /// The live entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &(Value, Value)> {
        self.entries.iter().flatten()
    }

    /// The live entries in insertion order, with their logical positions.
    pub fn positioned(&self) -> impl Iterator<Item = (u64, Value, Value)> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.map(|(k, v)| (self.position(i), k, v)))
    }

    /// The logical position the next inserted entry gets.
    pub fn end(&self) -> u64 {
        match &self.sparse {
            Some(s) => s.next,
            None => self.base + self.entries.len() as u64,
        }
    }

    /// The first live entry at logical position `*at` or after; moves `*at` just past it.
    #[inline(always)]
    pub fn next_entry(&self, at: &mut u64) -> Option<(Value, Value)> {
        // An iterator's next entry is usually the one right after its last.
        if self.sparse.is_none()
            && let Some(&Some(e)) = at
                .checked_sub(self.base)
                .and_then(|i| self.entries.get(usize::try_from(i).ok()?))
        {
            *at += 1;
            return Some(e);
        }
        self.seek(at)
    }

    /// Out of line, so iterators inline only the common case of `next_entry`.
    #[inline(never)]
    fn seek(&self, at: &mut u64) -> Option<(Value, Value)> {
        let mut i = match &self.sparse {
            Some(s) => s.positions.partition_point(|&q| q < *at),
            None => usize::try_from(at.saturating_sub(self.base)).unwrap_or(usize::MAX),
        };
        while let Some(e) = self.entries.get(i) {
            if let Some(e) = *e {
                *at = self.position(i) + 1;
                return Some(e);
            }
            i += 1;
        }
        None
    }

    fn position(&self, i: usize) -> u64 {
        match &self.sparse {
            Some(s) => s.positions[i],
            None => self.base + i as u64,
        }
    }

    #[inline]
    pub fn get(&self, key: MapKey) -> Option<Value> {
        let i = self.index.get(&key)?.wrapping_sub(self.shift);
        self.entries[i as usize].as_ref().map(|e| e.1)
    }

    #[inline]
    pub fn has(&self, key: MapKey) -> bool {
        self.index.contains_key(&key)
    }

    pub fn set(&mut self, key: MapKey, k: Value, v: Value) {
        let next = (self.entries.len() as u32).wrapping_add(self.shift);
        match self.index.entry(key) {
            std::collections::hash_map::Entry::Occupied(i) => {
                if let Some(e) = &mut self.entries[i.get().wrapping_sub(self.shift) as usize] {
                    e.1 = v;
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(next);
                let k = if let Value::Num(n) = k {
                    Value::Num(if n == 0.0 { 0.0 } else { n })
                } else {
                    k
                };
                self.entries.push(Some((k, v)));
                if let Some(s) = &mut self.sparse {
                    s.positions.push(s.next);
                    s.next += 1;
                }
                self.live += 1;
            }
        }
    }

    pub fn delete(&mut self, key: MapKey) -> bool {
        let Some(i) = self.index.remove(&key) else {
            return false;
        };
        self.entries[i.wrapping_sub(self.shift) as usize] = None;
        self.live -= 1;
        if self.entries.len() - self.live > self.live.max(32) {
            self.compact();
        }
        true
    }

    /// The index in the storage of the first slot at logical position `at` or after.
    fn slot_at(&self, at: u64) -> usize {
        match &self.sparse {
            Some(s) => s.positions.partition_point(|&q| q < at),
            None => usize::try_from(at.saturating_sub(self.base)).unwrap_or(usize::MAX),
        }
        .min(self.entries.len())
    }

    /// Up to `max` storage slots from logical position `*at` on, each live entry passed to `f`; moves `*at` past
    /// them. Returns how many slots it looked at, 0 at the end. Logical positions survive deletes and compaction, so
    /// the collector scans a `WeakMap` a part at a time while the program changes it.
    pub fn scan(&self, at: &mut u64, max: usize, mut f: impl FnMut(Value, Value)) -> usize {
        let from = self.slot_at(*at);
        let to = from.saturating_add(max).min(self.entries.len());
        for (k, v) in self.entries[from..to].iter().flatten() {
            f(*k, *v);
        }
        if to > from {
            *at = self.position(to - 1) + 1;
        }
        to - from
    }

    /// `scan` for the collector's weak sweep: deletes each entry whose object key is not `live`, and leaves the
    /// tombstones to `compact_within`, or to a later insert (`compact_before_growing`) or delete. Returns how many
    /// slots it looked at, 0 at the end.
    pub fn sweep_weak(&mut self, at: &mut u64, max: usize, live: impl Fn(Id) -> bool) -> usize {
        let from = self.slot_at(*at);
        let to = from.saturating_add(max).min(self.entries.len());
        for e in &mut self.entries[from..to] {
            if let Some((Value::Obj(id), _)) = *e
                && !live(id)
            {
                self.index.remove(&MapKey::Obj(id));
                *e = None;
                self.live -= 1;
            }
        }
        if to > from {
            *at = self.position(to - 1) + 1;
        }
        to - from
    }

    /// Before an insert into a weak table: if the storage is full and tombstones the collector left are most of it,
    /// compacts it rather than let it grow.
    pub fn compact_before_growing(&mut self) {
        if self.entries.len() == self.entries.capacity()
            && self.entries.len() - self.live > self.live.max(32)
        {
            self.compact();
        }
    }

    /// Compacts the storage if tombstones are most of it, as a delete would, when that touches at most `max` slots;
    /// returns how many it touched.
    pub fn compact_within(&mut self, max: usize) -> usize {
        let len = self.entries.len();
        if len - self.live <= self.live.max(32) || len > max {
            return 0;
        }
        self.compact();
        len
    }

    /// Entries added after a `clear()` follow every position handed out before it, so iterators continue with them.
    pub fn clear(&mut self) {
        let end = self.end();
        self.entries.clear();
        self.index.clear();
        self.live = 0;
        self.place(Vec::new(), end);
    }

    /// Drops the tombstones, keeping each survivor's logical position: those in front alone if few are left behind
    /// them, which moves the rest down without touching the index.
    #[inline(never)]
    fn compact(&mut self) {
        let end = self.end();
        let front = self.entries.iter().take_while(|e| e.is_none()).count();
        if self.entries.len() - self.live - front <= self.live.max(32) / 2 {
            self.entries.drain(..front);
            self.shift = self.shift.wrapping_add(front as u32);
            match self.sparse.take() {
                Some(mut s) => {
                    s.positions.drain(..front);
                    self.place(s.positions, end);
                }
                None => self.base += front as u64,
            }
            return;
        }
        let old = self.sparse.take();
        let mut slots = vec![0; self.entries.len()];
        let mut positions = Vec::with_capacity(self.live);
        let mut kept = 0;
        for (i, slot) in slots.iter_mut().enumerate() {
            *slot = kept as u32;
            if let Some(e) = self.entries[i] {
                self.entries[kept] = Some(e);
                positions.push(match &old {
                    Some(old) => old.positions[i],
                    None => self.base + i as u64,
                });
                kept += 1;
            }
        }
        self.entries.truncate(kept);
        for i in self.index.values_mut() {
            *i = slots[i.wrapping_sub(self.shift) as usize];
        }
        self.shift = 0;
        self.place(positions, end);
    }

    /// Gives the entries these increasing logical positions, below `end`, the position the next insert gets.
    fn place(&mut self, positions: Vec<u64>, end: u64) {
        match positions.first() {
            None => {
                self.base = end;
                self.sparse = None;
            }
            Some(&first) if first + positions.len() as u64 == end => {
                self.base = first;
                self.sparse = None;
            }
            Some(_) => {
                self.sparse = Some(Sparse {
                    positions,
                    next: end,
                })
            }
        }
    }

    /// Heap bytes backing this ordered map's entries, optional sparse positions, and hash index.
    pub(crate) fn heap_bytes(&self) -> usize {
        crate::mem_stats::vec_bytes(&self.entries)
            .saturating_add(
                self.sparse
                    .as_ref()
                    .map_or(0, |s| crate::mem_stats::vec_bytes(&s.positions)),
            )
            .saturating_add(crate::mem_stats::hash_table_bytes::<(MapKey, u32)>(
                self.index.capacity(),
            ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IterKind {
    Keys,
    Values,
    Entries,
}

pub enum GenState {
    /// Not running: its frame and its own value stack.
    Suspended(Box<SavedFrame>),
    /// Running on its own stack; the box holds the stack of whoever resumed it, until it yields or finishes.
    Running(Box<SavedFrame>),
    Done,
}

/// An async generator: its body, where it is, and the requests waiting for it.
pub struct AsyncGen {
    pub state: GenState,
    pub phase: AsyncPhase,
    pub queue: std::collections::VecDeque<AsyncRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AsyncPhase {
    Start,
    /// Suspended at a `yield`, waiting for a request.
    Yield,
    /// Running, or suspended at an `await` inside its body.
    Executing,
    /// Settling a `return` request after the body ended.
    AwaitingReturn,
    Completed,
}

/// A `next`, `throw` or `return` (0, 1, 2) request and the promise it answers.
pub struct AsyncRequest {
    pub kind: u8,
    pub value: Value,
    pub promise: Id,
}

/// Built-ins that `Op::Call` can evaluate directly on `Slot`s without building a native call argument slice.
/// Fits in the padding byte of `Kind::Native`, keeping `size_of::<Kind>() == 32`.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum FastMath {
    #[default]
    None = 0,
    GeneratorNext,
    StrCharCodeAt,
    Floor,
    Ceil,
    Trunc,
    Round,
    Abs,
    Sqrt,
    Sin,
    Cos,
    Log,
    Fround,
    Min,
    Max,
    Imul,
    /// With labels on, every built-in's class instead (`labels.rs`), which routes its calls through
    /// `Vm::call_labeled`: what it does with labeled arguments. A run with labels off has none of these.
    #[cfg(feature = "labels")]
    LabelPure,
    #[cfg(feature = "labels")]
    LabelPureNoCallback,
    #[cfg(feature = "labels")]
    LabelStore,
    #[cfg(feature = "labels")]
    LabelInvoke,
    #[cfg(feature = "labels")]
    LabelMapKey,
    #[cfg(feature = "labels")]
    LabelIterate,
    #[cfg(feature = "labels")]
    LabelSort,
    #[cfg(feature = "labels")]
    LabelLog,
    #[cfg(feature = "labels")]
    LabelHost,
    #[cfg(feature = "labels")]
    LabelHook,
    #[cfg(feature = "labels")]
    LabelRegExp,
    #[cfg(feature = "labels")]
    LabelAssign,
    /// `Array.prototype.join` and `String.prototype.concat`, which keep where labeled parts are in what they join.
    #[cfg(feature = "labels")]
    LabelJoin,
}

#[cfg(feature = "labels")]
impl FastMath {
    /// Whether it is a label class (see above).
    #[inline(always)]
    pub fn is_label(self) -> bool {
        self as u8 >= FastMath::LabelPure as u8
    }

    /// The label class of a code (`as u8`), as a snapshot saves it.
    pub fn label_class(code: u8) -> Option<FastMath> {
        use FastMath::*;
        [
            LabelPure,
            LabelPureNoCallback,
            LabelStore,
            LabelInvoke,
            LabelMapKey,
            LabelIterate,
            LabelSort,
            LabelLog,
            LabelHost,
            LabelHook,
            LabelRegExp,
            LabelAssign,
            LabelJoin,
        ]
        .into_iter()
        .find(|c| *c as u8 == code)
    }
}

pub enum Kind {
    Ordinary,
    Array(Vec<Value>),
    Arguments(Vec<Value>),
    Closure(Box<Closure>),
    Native {
        f: NativeFn,
        data: Value,
        name: Atom,
        length: u8,
        ctor: bool,
        fast: FastMath,
    },
    Bound(Box<(Value, Value, Vec<Value>)>),
    Error(Option<Box<Failure>>),
    Promise(Box<PromiseData>),
    Map(Box<OrderedMap>),
    Set(Box<OrderedMap>),
    Generator(GenState),
    ArrayIter {
        target: Id,
        pos: u32,
        kind: IterKind,
    },
    MapIter {
        target: Id,
        /// The logical position to continue from (see `OrderedMap`), `u64::MAX` once done.
        pos: u64,
        kind: IterKind,
    },
    StrIter {
        s: crate::strings::StrId,
        pos: u32,
    },
    ListIter {
        items: Arc<[Value]>,
        pos: u32,
    },
    /// A path into a host namespace among the globals, the reference's `HostNamespace`.
    Namespace(NsPath),
    /// An ordinary object whose keys missing from it and its prototypes are the host's. The three slots are
    /// `get`, `set` and `delete`: a read calls `get` (this, key, computed), a write calls `set` (this, key, value,
    /// computed) when it is a function, and a delete calls `delete` (this, key, computed) when it is a function.
    /// `computed` is `false` for a static name (`ob.k`) and `true` for a bracket key (`ob['k']`, `ob[expr]`,
    /// `ob[0]`). Made only by [`HostCtx::host_items`](crate::HostCtx::host_items) and its sibling
    /// [`HostCtx::host_items_with_delete`](crate::HostCtx::host_items_with_delete).
    HostItems(Box<[Value; 3]>),
    /// Shared state of a promise's resolve/reject pair: the promise, and whether either already ran.
    Resolvers {
        promise: Id,
        done: bool,
    },
    /// Shared state of a `Promise.all`-family combinator.
    Combinator(Box<Combinator>),
    RegExp(Box<crate::builtins::regexp::RegExpData>),
    /// A Date's time value.
    Date(f64),
    Bytes(Box<crate::builtins::bytes::Bytes>),
    /// A typed array buffer's bytes, which its views and its `ArrayBuffer` (`Bytes`) reference by id. Programs never
    /// see it. Its prototype slot holds its `ArrayBuffer` object once one is made, so every view gives the same one.
    Storage(Vec<u8>),
    TextDecoder(Box<crate::builtins::bytes::Decoder>),
    WeakMap(Box<OrderedMap>),
    WeakSet(Box<OrderedMap>),
    IterHelper(Box<crate::builtins::iterator::Helper>),
    Url(Box<crate::builtins::web::UrlData>),
    SearchParams(Box<crate::builtins::web::Params>),
    Headers(Box<crate::builtins::web::HeaderList>),
    /// A live iterator over a standard-library collection.
    /// A crossing to the host in progress (see `cross`).
    Cross(Box<crate::cross::Cross>),
    ExoticIter {
        target: Id,
        pos: u32,
        kind: IterKind,
    },
    AsyncGenerator(Box<AsyncGen>),
    /// An async iterator over a sync one, for `for await` and an async generator's `yield*`.
    AsyncFromSync {
        sync: Id,
        next: Value,
    },
    /// An object with accessors the host answers, such as a streaming response.
    /// The getter and setter of an accessor property (see `ACCESSOR`), never reachable as a value.
    Accessor(Box<Accessor>),
    /// The integer of a `Value::Big`, immutable and never reachable as an object: in place up to 128 bits, boxed beyond (`BigNum`).
    BigInt(crate::builtins::bigint::BigNum),
    /// The value and label set of a `Value::Lbl` (see `labels.rs`), immutable and never reachable as an object. The
    /// value is never labeled itself.
    #[cfg(feature = "labels")]
    Labeled {
        value: Value,
        set: u32,
    },
    /// A labeled string the program joined from labeled and plain text, with where its labeled parts are
    /// (`label_vm.rs`): as `Labeled` otherwise.
    #[cfg(feature = "labels")]
    LabeledText(Box<LabeledText>),
}

/// What `Kind::LabeledText` holds: the text, its label set, and its labeled parts, in order and apart.
#[cfg(feature = "labels")]
#[derive(Clone)]
pub struct LabeledText {
    pub value: Value,
    pub set: u32,
    pub parts: TextParts,
}

/// The labeled parts of a `LabeledText`: one in place, as most joined text has, or more.
#[cfg(feature = "labels")]
#[derive(Clone)]
pub enum TextParts {
    One(TextPart),
    Many(Box<[TextPart]>),
}

#[cfg(feature = "labels")]
impl TextParts {
    /// The parts of a list of them: none for an empty one.
    pub fn of(parts: Vec<TextPart>) -> Option<TextParts> {
        match parts.len() {
            0 => None,
            1 => parts.first().copied().map(TextParts::One),
            _ => Some(TextParts::Many(parts.into_boxed_slice())),
        }
    }
}

#[cfg(feature = "labels")]
impl std::ops::Deref for TextParts {
    type Target = [TextPart];

    fn deref(&self) -> &[TextPart] {
        match self {
            TextParts::One(p) => std::slice::from_ref(p),
            TextParts::Many(parts) => parts,
        }
    }
}

/// A labeled part of a `LabeledText`: a range of its UTF-16 code units and the label set of what was joined there.
#[cfg(feature = "labels")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextPart {
    pub start: u32,
    pub end: u32,
    pub set: u32,
}

#[derive(Clone)]
pub struct Combinator {
    pub kind: CombKind,
    pub promise: Id,
    pub values: Vec<Value>,
    pub remaining: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CombKind {
    All,
    AllSettled,
    Any,
}

pub const NON_EXTENSIBLE: u8 = 1;
pub const FROZEN: u8 = 2;
pub const SEALED: u8 = 4;
/// A function whose own `name` was deleted; it reads the inherited one.
pub const NAME_DELETED: u8 = 8;
/// A function whose own `length` was deleted; it reads the inherited one.
pub const LENGTH_DELETED: u8 = 16;
/// An array too long for its items: they hold a dense prefix, and its other elements and its length are own
/// properties (see `Vm::array_len`).
pub const SPARSE: u8 = 32;
/// A built-in callback sites don't admit (the reference's `callback: false`): the `Promise` statics and `Symbol`.
pub const NOT_CALLBACK: u8 = 64;
/// A program accessor was defined here at some point (the reference's `hasProgramAccessors`): the bulk readers' cue to
/// take their slow paths.
pub const ACCESSORS: u8 = 128;

pub struct Obj {
    pub proto: Option<Id>,
    pub props: Props,
    pub kind: Kind,
    pub flags: u8,
    /// Set once a reference to this object has been stored in a data container (array, arguments, or object property).
    /// An uncontained object can only form a cycle with itself.
    pub contained: bool,
    /// The native `JSON.stringify` walk that last visited it (`Vm::json_walk`); it fits in the padding.
    pub visit: u32,
}

impl Obj {
    pub fn new(proto: Option<Id>, kind: Kind) -> Obj {
        Obj {
            proto,
            props: Props::default(),
            kind,
            flags: 0,
            contained: false,
            visit: 0,
        }
    }

    pub fn new_contained(proto: Option<Id>, kind: Kind, contained: bool) -> Obj {
        Obj {
            proto,
            props: Props::default(),
            kind,
            flags: 0,
            contained,
            visit: 0,
        }
    }

    /// A run's copy of an object of the image, whose kinds are the few with nothing a run owns alone. Its properties
    /// stay the image's until the run writes one.
    pub(crate) fn clone_base(&'static self) -> Obj {
        let kind = match &self.kind {
            Kind::Ordinary => Kind::Ordinary,
            Kind::Array(items) => Kind::Array(items.clone()),
            Kind::Native {
                f,
                data,
                name,
                length,
                ctor,
                fast,
            } => Kind::Native {
                f: *f,
                data: *data,
                name: *name,
                length: *length,
                ctor: *ctor,
                fast: *fast,
            },
            Kind::Accessor(a) => Kind::Accessor(a.clone()),
            Kind::Namespace(n) => Kind::Namespace(*n),
            Kind::Error(None) => Kind::Error(None),
            Kind::Date(t) => Kind::Date(*t),
            _ => unreachable!("a fresh runtime makes no object of this kind"),
        };
        Obj {
            proto: self.proto,
            props: self.props.shared(),
            kind,
            flags: self.flags,
            contained: true,
            visit: 0,
        }
    }

    /// Freezes an object from a finished boot VM into an immutable `BootImage` entry:
    /// converts non-empty `Items::Own` into `Items::Boot(Arc<[Prop]>)` while keeping
    /// `Items::Shared` and sharing `Props::index` via `Arc`.
    pub(crate) fn freeze_boot(&self) -> Result<Obj, &'static str> {
        self.clone_boot_with(self.props.freeze_boot())
    }

    /// Clones an object from a cached `BootImage` into a VM's owned base heap (materializing
    /// `Base::Own` on first mutation). Preserves `Items::Shared`, `Items::Boot`, and
    /// `Props::index` `Arc`s so untouched objects remain copy-on-write.
    pub(crate) fn clone_boot(&self) -> Result<Obj, &'static str> {
        self.clone_boot_with(self.props.clone())
    }

    fn clone_boot_with(&self, props: Props) -> Result<Obj, &'static str> {
        let kind = match &self.kind {
            Kind::Ordinary => Kind::Ordinary,
            Kind::Array(items) => Kind::Array(items.clone()),
            Kind::Arguments(items) => Kind::Arguments(items.clone()),
            Kind::Closure(c) => Kind::Closure(c.clone()),
            Kind::Native {
                f,
                data,
                name,
                length,
                ctor,
                fast,
            } => Kind::Native {
                f: *f,
                data: *data,
                name: *name,
                length: *length,
                ctor: *ctor,
                fast: *fast,
            },
            Kind::Bound(b) => Kind::Bound(b.clone()),
            Kind::Error(e) => Kind::Error(e.clone()),
            Kind::Promise(p) => {
                // `vm::Reaction` is not `Clone`, so settled promises clone cleanly while promises with
                // pending reactions cannot be cached in a boot image.
                if !p.reactions.is_empty() {
                    return Err("boot module left pending promise reactions");
                }
                Kind::Promise(Box::new(PromiseData {
                    state: p.state.clone(),
                    reactions: Vec::new(),
                    site: p.site,
                    thrown: p.thrown.clone(),
                }))
            }
            Kind::Map(m) => Kind::Map(m.clone()),
            Kind::Set(m) => Kind::Set(m.clone()),
            Kind::WeakMap(m) => Kind::WeakMap(m.clone()),
            Kind::WeakSet(m) => Kind::WeakSet(m.clone()),
            Kind::Generator(g) => match g {
                GenState::Done => Kind::Generator(GenState::Done),
                GenState::Suspended(_) | GenState::Running(_) => {
                    return Err("boot module left an active generator or host crossing");
                }
            },
            Kind::ArrayIter { target, pos, kind } => Kind::ArrayIter {
                target: *target,
                pos: *pos,
                kind: *kind,
            },
            Kind::MapIter { target, pos, kind } => Kind::MapIter {
                target: *target,
                pos: *pos,
                kind: *kind,
            },
            Kind::StrIter { s, pos } => Kind::StrIter { s: *s, pos: *pos },
            Kind::ListIter { items, pos } => Kind::ListIter {
                items: items.clone(),
                pos: *pos,
            },
            Kind::Namespace(n) => Kind::Namespace(*n),
            Kind::HostItems(hooks) => Kind::HostItems(hooks.clone()),
            Kind::Resolvers { promise, done } => Kind::Resolvers {
                promise: *promise,
                done: *done,
            },
            Kind::Combinator(c) => Kind::Combinator(c.clone()),
            Kind::RegExp(r) => Kind::RegExp(r.clone()),
            Kind::Date(t) => Kind::Date(*t),
            Kind::Bytes(b) => Kind::Bytes(b.clone()),
            Kind::Storage(v) => Kind::Storage(v.clone()),
            Kind::TextDecoder(d) => Kind::TextDecoder(d.clone()),
            Kind::IterHelper(h) => Kind::IterHelper(h.clone()),
            // Cloned field by field so `builtins/web.rs` needs no extra derives.
            Kind::Url(u) => Kind::Url(Box::new(crate::builtins::web::UrlData {
                url: u.url.clone(),
                params: u.params,
            })),
            Kind::SearchParams(p) => Kind::SearchParams(Box::new(crate::builtins::web::Params {
                list: p.list.clone(),
                url: p.url,
            })),
            Kind::Headers(h) => Kind::Headers(Box::new(crate::builtins::web::HeaderList {
                list: h.list.clone(),
            })),
            Kind::Cross(_) => {
                return Err("boot module left an active generator or host crossing");
            }
            Kind::ExoticIter { target, pos, kind } => Kind::ExoticIter {
                target: *target,
                pos: *pos,
                kind: *kind,
            },
            Kind::AsyncGenerator(_) => {
                return Err("boot module left an active generator or host crossing");
            }
            Kind::AsyncFromSync { sync, next } => Kind::AsyncFromSync {
                sync: *sync,
                next: *next,
            },
            Kind::Accessor(a) => Kind::Accessor(a.clone()),
            Kind::BigInt(n) => Kind::BigInt(n.clone()),
            #[cfg(feature = "labels")]
            Kind::Labeled { value, set } => Kind::Labeled {
                value: *value,
                set: *set,
            },
            #[cfg(feature = "labels")]
            Kind::LabeledText(t) => Kind::LabeledText(t.clone()),
        };
        Ok(Obj {
            proto: self.proto,
            props,
            kind,
            flags: self.flags,
            contained: self.contained,
            visit: 0,
        })
    }

    pub fn is_callable(&self) -> bool {
        match &self.kind {
            Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => true,
            Kind::Namespace(n) => !n.is_root(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u64) -> (MapKey, Value) {
        (MapKey::Num((n as f64).to_bits()), Value::Num(n as f64))
    }

    fn num(v: Value) -> f64 {
        match v {
            Value::Num(n) => n,
            _ => unreachable!(),
        }
    }

    fn keys(m: &OrderedMap) -> Vec<f64> {
        m.iter().map(|(k, _)| num(*k)).collect()
    }

    /// A small deterministic generator.
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }

    fn assert_bounded(m: &OrderedMap) {
        assert!(
            m.entries.len() <= m.live + m.live.max(32),
            "{} slots for {} entries",
            m.entries.len(),
            m.live
        );
    }

    #[test]
    fn churn_around_two_thousand_entries_stays_within_twice_the_live_ones() {
        // A Map deleting random keys, and a Set deleting its oldest: 400k operations each around 2,000 entries.
        let (mut map, mut set) = (OrderedMap::default(), OrderedMap::default());
        let (mut live, mut order) = (Vec::new(), std::collections::VecDeque::new());
        let mut rng = 7;
        for n in 0..200_000u64 {
            let (k, v) = key(n);
            map.set(k, v, v);
            set.set(k, v, Value::Undef);
            live.push(n);
            order.push_back(n);
            if live.len() > 2000 {
                let gone = live.swap_remove(lcg(&mut rng) as usize % live.len());
                assert!(map.delete(key(gone).0));
                assert!(set.delete(key(order.pop_front().unwrap()).0));
            }
            assert_bounded(&map);
            assert_bounded(&set);
        }
        live.sort_unstable();
        let mut got = keys(&map);
        got.sort_by(f64::total_cmp);
        assert_eq!(got, live.iter().map(|&n| n as f64).collect::<Vec<_>>());
        assert_eq!(
            keys(&set),
            order.iter().map(|&n| n as f64).collect::<Vec<_>>()
        );
        assert_eq!(map.get(key(199_999).0).map(num), Some(199_999.0));
    }

    #[test]
    fn a_permanent_first_key_with_churn_behind_it_stays_bounded() {
        let mut m = OrderedMap::default();
        let (k, v) = key(u64::MAX >> 12);
        m.set(k, v, v);
        for n in 0..400_000u64 {
            let (k, v) = key(n);
            m.set(k, v, v);
            if n >= 2000 {
                assert!(m.delete(key(n - 2000).0));
            }
            assert_bounded(&m);
        }
        assert!(m.sparse.is_some());
        let got = keys(&m);
        assert_eq!(got[0], (u64::MAX >> 12) as f64);
        assert_eq!(
            got[1..],
            (398_000..400_000).map(|n| n as f64).collect::<Vec<_>>()[..]
        );
        let mut at = 0;
        assert_eq!(m.next_entry(&mut at).map(|e| num(e.0)), Some(num(v)));
        assert_eq!(m.get(key(399_999).0).map(num), Some(399_999.0));
    }

    /// The collector's weak scan and sweep go a few slots at a time while deletes compact the map and inserts follow:
    /// the scan sees each entry there throughout exactly once, and the sweep leaves exactly the live keys.
    #[test]
    fn weak_scan_and_sweep_resume_through_compaction() {
        fn obj(n: u32) -> (MapKey, Value) {
            (MapKey::Obj(n), Value::Obj(n))
        }
        fn id(v: &Value) -> u32 {
            match v {
                Value::Obj(n) => *n,
                _ => unreachable!(),
            }
        }
        /// A few deletes and inserts, as the program makes between two steps.
        fn churn(m: &mut OrderedMap, present: &mut Vec<u32>, next: &mut u32, rng: &mut u64) {
            for _ in 0..lcg(rng) % 8 {
                if !lcg(rng).is_multiple_of(4) && !present.is_empty() {
                    // The sweep may have deleted it first.
                    let gone = present.swap_remove(lcg(rng) as usize % present.len());
                    m.delete(obj(gone).0);
                } else {
                    let (k, v) = obj(*next);
                    m.set(k, v, v);
                    present.push(*next);
                    *next += 1;
                }
            }
        }
        let mut rng = 5;
        for _ in 0..50 {
            let mut m = OrderedMap::default();
            let mut present: Vec<u32> = (0..500).collect();
            for &n in &present {
                let (k, v) = obj(n);
                m.set(k, v, v);
            }
            let mut next = 500;
            let start = present.clone();
            let (mut seen, mut at) = (Vec::new(), 0);
            let mut compactions = 0;
            while m.scan(&mut at, 3, |k, _| seen.push(id(&k))) > 0 {
                let slots = m.entries.len();
                churn(&mut m, &mut present, &mut next, &mut rng);
                compactions += usize::from(m.entries.len() < slots);
            }
            assert!(compactions > 0);
            let mut counts = std::collections::HashMap::new();
            for n in seen {
                *counts.entry(n).or_insert(0) += 1;
            }
            assert!(counts.values().all(|&c| c == 1));
            for n in start.iter().filter(|n| present.contains(n)) {
                assert_eq!(counts.get(n), Some(&1), "{n} stayed but was not scanned");
            }
            // Keys made during the sweep are black, as the program's are.
            let born = next;
            let mut at = 0;
            while m.sweep_weak(&mut at, 3, |n| n % 2 == 0 || n >= born) > 0 {
                churn(&mut m, &mut present, &mut next, &mut rng);
            }
            let mut left: Vec<u32> = m.iter().map(|(k, _)| id(k)).collect();
            left.sort_unstable();
            let mut want: Vec<u32> = present
                .iter()
                .copied()
                .filter(|&n| n % 2 == 0 || n >= born)
                .collect();
            want.sort_unstable();
            assert_eq!(left, want);
            assert_eq!(m.live, left.len());
            for &n in &left {
                assert!(m.get(obj(n).0).is_some_and(|v| id(&v) == n));
            }
        }
    }

    /// Cursors over a compacting map step exactly as over a list that only ever gains tombstones.
    #[test]
    fn cursors_follow_logical_positions_through_compaction_and_clear() {
        let mut m = OrderedMap::default();
        let mut model: Vec<Option<u64>> = Vec::new();
        let mut slot = std::collections::HashMap::new();
        let mut live = Vec::new();
        let mut cursors = [(0u64, 0usize); 4];
        let mut rng = 11;
        let mut next = 0;
        for round in 0..200_000 {
            match lcg(&mut rng) % 100 {
                0..45 => {
                    let (k, v) = key(next);
                    m.set(k, v, v);
                    slot.insert(next, model.len());
                    model.push(Some(next));
                    live.push(next);
                    next += 1;
                }
                45..90 if !live.is_empty() => {
                    let gone = live.swap_remove(lcg(&mut rng) as usize % live.len());
                    assert!(m.delete(key(gone).0));
                    model[slot.remove(&gone).unwrap()] = None;
                }
                90 if round % 7 == 0 => {
                    m.clear();
                    model.iter_mut().for_each(|e| *e = None);
                    slot.clear();
                    live.clear();
                }
                _ => {
                    let (at, i) = &mut cursors[lcg(&mut rng) as usize % 4];
                    while *i < model.len() && model[*i].is_none() {
                        *i += 1;
                    }
                    let want = model.get(*i).copied().flatten();
                    if want.is_some() {
                        *i += 1;
                    }
                    let got = m.next_entry(at).map(|e| num(e.0));
                    assert_eq!(got, want.map(|n| n as f64));
                }
            }
            assert_bounded(&m);
        }
    }
}
