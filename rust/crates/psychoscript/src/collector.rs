//! Incremental mark-sweep for long-lived runs, in the style of Lua 5.1.
//!
//! Objects, closure cells and strings keep their ids: a freed slot goes on a free list and a later allocation reuses
//! it. A cycle runs Idle → Mark → SweepWeak → Sweep → Idle (skipping SweepWeak when marking reached no `WeakMap` or
//! `WeakSet`, and ending Sweep with `Trim` after a spike), a bounded step at a time, and only at safe points
//! (`Vm::gc_point`), where every live value is in the VM's structures. Steps are paid for by allocation: a run that
//! allocates nothing does no collector work, and a run that never reaches the first threshold never collects at all.
//!
//! - Allocation stays a compare and a push. Each arena compares its length with a limit, which is the room left
//!   before the next cycle; at the limit, or whenever a free list holds slots or a cycle runs, the limit is 0 and the
//!   cold path (`gc_alloc` and friends) reuses slots, colours them and counts the debt that schedules steps.
//! - Colours: white (unreached), grey (reached, references not traced yet), black, and free. What a cycle allocates
//!   survives it: a new object is black while marking, and black or white during the sweep depending on whether the
//!   sweep has passed its slot. Cells and strings made after the cycle started are beyond the sweep's end, so they
//!   survive without a colour.
//! - Marking keeps a snapshot of the heap as the cycle started (Yuasa): the roots are scanned once, at the start, and
//!   everything they reached then survives. The first write to an object while marking traces it before the write
//!   (`Heap`'s `IndexMut`), overwriting a cell shades its old value (`Vm::gc_cell_write`), and reading a value from a
//!   `WeakMap` while marking shades that value (`Vm::gc_shade_value`), so no reference the snapshot held is lost.
//!   Values only move between the roots and the heap, and the roots need no barrier: what the program can reach later
//!   was in the snapshot or is new, hence black.
//! - `WeakMap` and `WeakSet` entries are ephemerons (Hayes, 1997): an entry lives while its table and its key do.
//!   Marking scans each live `WeakMap`'s entries in parts, between its other work, by logical position, which the
//!   program's deletes and compaction keep (`Marker::scan_weak`). An entry whose key is marked marks its value; the
//!   value of one whose key is white waits under the key, and the key's tracing releases it, to be marked a value at a
//!   time. Marking ends when nothing is grey or released and every live `WeakMap` is scanned: what still waits has a
//!   key nothing reached. That end needs no further pass, of the roots or of the tables. `SweepWeak` then deletes the
//!   entries with white keys from the live `WeakMap`s and `WeakSet`s, a part at a time, before `Sweep` frees any
//!   object. A run that has made no weak table (`Heap::weak`) marks with a loop of its own, which does none of this.
//! - Work is counted in slots traced, and an object's long part (properties, elements, entries) is traced, a weak
//!   table scanned and swept, `CHUNK` slots at a time, and a key's waiting values marked one at a time, so a step stays
//!   short whatever the objects' and tables' sizes. Only the barrier traces a whole object at once.
//! - The collector's state lives only in memory. A snapshot taken between steps, in any phase, saves the heap as it
//!   is, garbage and the entries of dead keys included, and the resumed run starts with no cycle: its first cycle
//!   collects them.
//! - Stack slots hold a cell as its raw index, which reads as a tiny number, so the stack is scanned conservatively for
//!   cells: a slot whose bits are a valid cell index keeps that cell. Zero keeps cell 0.
//! - What a fresh runtime makes (objects, strings, cells and atoms below `snapshot_base`, a compiled program's atoms
//!   among them) is permanent.
//! - An atom lives exactly as long as its string. Marking an object marks its keys' atoms, a Map or Set keeps a string
//!   key as its atom's string, and so does `JSON.stringify` for the keys it holds. The interner is a weak table: while
//!   a cycle runs, an atom it gives out is shaded, as anything the program obtains then is black. The sweep frees the
//!   atoms whose strings were not reached, before it frees strings, and the interner reuses their ids.
//! - Short strings share an arena buffer. Once it is large a cycle retires it: the sweep copies its surviving strings
//!   out, and the cycle after drops it. Any other shared buffer is dropped once no live string points into it.
//! - Snapshots save a freed object as an empty object, a freed string as "" and a freed cell as undefined, which a
//!   resumed run collects again, and a freed atom as null, which it restores as a free id.

use std::borrow::Cow;
use std::ops::{Deref, DerefMut, Index, IndexMut};

use crate::object::{Kind, Obj};
use crate::reach::Ref;
use crate::strings::{Atom, NO_ATOM, NO_GROW, StrBuf, StrId, Strings};
use crate::value::{Id, Slot, Value};
use crate::vm::{MAX_OBJECTS, MAX_STRINGS, Vm};

const WHITE: u8 = 0;
const GREY: u8 = 1;
const BLACK: u8 = 2;
const FREE: u8 = 3;

/// Slots in use (objects, cells and strings) at which the first cycle starts while the program computes. A short
/// program, which most are, stays below it and never collects: it ends first, and its whole heap goes at once.
const FIRST: usize = 64 * 1024;
/// The least room a cycle leaves before the next one starts while the program computes, so a small heap does not
/// collect all the time.
const FLOOR: usize = 64 * 1024;
/// A run that stops to wait for the host collects there, whole, once it has made this many slots since its last
/// cycle (and half of what that cycle left): the wait is time the program was not going to use, so a long-lived run,
/// which waits between its events, stays small without a program that only computes paying for it.
const IDLE_ROOM: usize = 8 * 1024;
/// The most slots in use for a whole cycle at a wait: beyond it a cycle takes longer than a wait should, and the
/// run collects in steps as it allocates.
const IDLE_MAX: usize = 256 * 1024;
/// Allocations between steps.
const STEP: usize = 256;
/// Work units per allocation: enough to finish a cycle before the heap grows by about half. A unit is about what
/// tracing one slot costs, a nanosecond or so.
const MUL: usize = 128;
/// The most work units in one step, which bounds its pause.
const MAX_WORK: usize = 64 * 1024;
/// What freeing a slot's contents, or giving a string text of its own, costs on top: a call to the allocator.
const FREE_WORK: usize = 16;
/// The most heap chunks a step frees after a spike (`Trim`), each a call to the allocator for 256 KiB.
const TRIM_CHUNKS: usize = 2;
/// What moving a slot to the rebuilt free list costs (`Trim`): the list is new memory, which the system has to map.
const MOVE_WORK: usize = 4;
/// What deleting a dead entry from a weak table costs on top of looking at its slot.
const WEAK_DELETE: usize = 4;
/// The short strings' buffer is retired at a cycle's start once it holds this many bytes.
const ARENA_RETIRE: usize = 64 * 1024;
/// Slots of one object traced at a time; a few in the stress mode, so objects are often traced in part.
const CHUNK: usize = 4096;
const STRESS_CHUNK: usize = 3;
/// The least work units per step in the stress mode, where steps are as small as the debt allows, so cycles
/// interleave with the program as much as possible.
const STRESS_WORK: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Phase {
    #[default]
    Idle,
    /// Marking, then, with `Heap::marking` off, sweeping the weak tables (`SweepWeak`), which colours what it allocates
    /// as marking does. One variant for both keeps the allocation paths' matches as they are.
    Mark,
    Sweep,
}

/// Whether the stress mode is on: a cycle runs all the time, in tiny steps at every safe point the run reaches while
/// it allocates. Internal; tests turn it on with `PSYCHOSCRIPT_GC_STRESS=1` to find missing roots and barriers.
fn stress() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PSYCHOSCRIPT_GC_STRESS").is_some_and(|v| v == "1"))
}

/// Objects to a chunk of the heap: 4,096 of them are 256 KiB.
const HEAP_CHUNK_BITS: u32 = 12;
const HEAP_CHUNK: usize = 1 << HEAP_CHUNK_BITS;
const HEAP_CHUNK_MASK: usize = HEAP_CHUNK - 1;

/// From this many slots on, a full arena moves to a new allocation instead of growing in place.
const ARENA_MOVE_FROM: usize = 4096;

/// Makes room in a full arena (cells, strings) for more slots. A large one moves to a new allocation of twice the
/// size rather than growing in place: macOS does not reuse a large block that `realloc` grew once it is freed, so a
/// process running one large program after another would keep every arena it ever grew.
#[cold]
#[inline(never)]
pub(crate) fn grow_arena<T>(v: &mut Vec<T>) {
    let n = v.len();
    if n < ARENA_MOVE_FROM {
        // A small one grows in place by a quarter: doubled, a short program's would be half unused.
        return v.reserve_exact((n / 4).max(64));
    }
    let mut bigger = Vec::with_capacity(n * 2);
    bigger.append(v);
    *v = bigger;
}

pub(crate) fn first_limit() -> usize {
    if stress() { 0 } else { FIRST }
}

/// The run's objects. The first write to an object while marking traces it first: every `heap[id]` that may write
/// goes through `IndexMut`.
pub struct Heap {
    /// The objects, `CHUNK` to a chunk, every chunk but the last full: object `i` is `chunks[i >> HEAP_CHUNK_BITS][i &
    /// CHUNK_MASK]`. A chunk is allocated at its full size and never grows, except the first, which starts small for
    /// the many runs that make few objects. One vector for them all would grow with `realloc`, which leaves up to
    /// half of it unused, and macOS does not reuse a large block `realloc` grew once it is freed: a process running
    /// one large program after another kept every heap it ever grew.
    chunks: Vec<Vec<Obj>>,
    /// The fresh runtime's objects, which have the first ids: the image's own, read in place, until the run writes
    /// one, which copies them all (`own_base`). Most runs never do. Object `i` past them is at `i - base.len()` in
    /// the chunks. Empty in a heap made from scratch, as the image's is.
    base: Base,
    len: usize,
    pub(crate) marking: bool,
    /// The run has made a `WeakMap` or `WeakSet`: marking looks for the tables it reaches and the keys values wait for,
    /// and a run with none pays nothing for them.
    pub(crate) weak: bool,
    marks: Marks,
}

enum Base {
    Shared(&'static [Obj]),
    Own(Vec<Obj>),
}

impl Base {
    #[inline(always)]
    fn get(&self) -> &[Obj] {
        match self {
            Base::Shared(objs) => objs,
            Base::Own(objs) => objs,
        }
    }
}

#[derive(Default)]
struct Marks {
    color: Vec<u8>,
    grey: Vec<Id>,
    /// A long object traced in part: its id and the first slot of its bulk (`reach::bulk`) not traced yet.
    resume: Option<(Id, usize)>,
    /// Strings, cells and atoms the barrier reached, which the next step marks: their colours are not the heap's.
    pending: Vec<Ref>,
}

/// A cycle's weak tables and the values waiting for their keys, made when marking reaches the first table.
#[derive(Default)]
pub(crate) struct Weak {
    /// The live `WeakMap`s and `WeakSet`s, in the order marking reached them: marking scans the maps' entries, and
    /// `SweepWeak` sweeps them all.
    tables: Vec<Id>,
    /// Where the scan of `tables` is, and later the weak sweep: the index of a table, and the logical position of its
    /// next entry.
    at: (usize, u64),
    /// Per object, the first of the `WeakMap` values waiting for it, a white key, to be marked (`parked`, from 1; 0
    /// for none). Empty until a value waits.
    waiting: Vec<u32>,
    /// A value waiting for its key, and the next value waiting for the same key (from 1; 0 for none).
    parked: Vec<(Value, u32)>,
    /// Lists of values whose key was traced, which marking marks a value at a time.
    released: Vec<u32>,
}

impl Weak {
    #[inline(never)]
    fn release(&mut self, id: Id) {
        if let Some(first) = self.waiting.get_mut(id as usize)
            && *first != 0
        {
            self.released.push(std::mem::take(first));
        }
    }

    /// Whether every value released is marked and every table scanned.
    fn done(&self) -> bool {
        self.released.is_empty() && self.at.0 >= self.tables.len()
    }
}

impl Heap {
    pub fn with_capacity(n: usize) -> Heap {
        Heap {
            chunks: vec![Vec::with_capacity(n.min(HEAP_CHUNK))],
            base: Base::Own(Vec::new()),
            len: 0,
            marking: false,
            weak: false,
            marks: Marks::default(),
        }
    }

    /// A run's heap over the image's, whose objects it reads in place, with room for a small program's own.
    pub(crate) fn clone_base(&'static self) -> Heap {
        let mut heap = Heap::with_capacity(34);
        // The image's heap is made from scratch, so all of it is in its first chunk.
        let objs = &self.chunks[0][..];
        heap.base = Base::Shared(objs);
        heap.len = objs.len();
        heap
    }

    /// The fresh runtime's objects as the run's own, copied from the image's at the first write to one.
    #[cold]
    #[inline(never)]
    fn own_base(&mut self) -> &mut Vec<Obj> {
        if let Base::Shared(objs) = self.base {
            self.base = Base::Own(objs.iter().map(Obj::clone_base).collect());
        }
        match &mut self.base {
            Base::Own(objs) => objs,
            Base::Shared(_) => unreachable!("made its own above"),
        }
    }

    /// The bytes of storage object `i` (`Kind::Storage`), past the barrier: bytes hold no references, so writing them
    /// changes nothing marking must see.
    #[inline(always)]
    pub(crate) fn bytes_of(&mut self, i: Id) -> Option<&mut Vec<u8>> {
        if i as usize >= self.len {
            return None;
        }
        match &mut self.slot_mut(i as usize).kind {
            Kind::Storage(data) => Some(data),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// The objects in id order.
    pub fn iter(&self) -> impl Iterator<Item = &Obj> {
        self.base.get().iter().chain(self.chunks.iter().flatten())
    }

    #[inline(always)]
    fn slot(&self, i: usize) -> &Obj {
        let base = self.base.get();
        match base.get(i) {
            Some(o) => o,
            None => {
                let i = i - base.len();
                &self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]
            }
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    fn slot_mut(&mut self, i: usize) -> &mut Obj {
        let base = self.base.get().len();
        if i < base {
            return &mut self.own_base()[i];
        }
        let i = i - base;
        &mut self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]
    }

    #[inline(always)]
    pub fn push(&mut self, o: Obj) {
        match self.chunks.last_mut() {
            Some(last) if last.len() < last.capacity() => last.push(o),
            _ => self.push_slow(o),
        }
        self.len += 1;
    }

    /// `push` with the last chunk at its capacity: the first chunk doubles until it is whole, then each new chunk
    /// is allocated whole.
    #[cold]
    #[inline(never)]
    fn push_slow(&mut self, o: Obj) {
        match self.chunks.last_mut() {
            Some(last) if last.capacity() < HEAP_CHUNK => {
                let more = last.capacity().clamp(16, HEAP_CHUNK - last.capacity());
                last.reserve_exact(more);
                last.push(o);
            }
            _ => {
                let mut chunk = Vec::with_capacity(HEAP_CHUNK);
                chunk.push(o);
                self.chunks.push(chunk);
            }
        }
    }

    /// Fills freed slot `i`, past the barrier: a reused slot is black or white already. The sweep left an empty
    /// object there, which owns no memory, so it is forgotten rather than dropped: that keeps drop code out of every
    /// `alloc`.
    #[inline(always)]
    pub(crate) fn put(&mut self, i: usize, o: Obj) {
        std::mem::forget(std::mem::replace(self.slot_mut(i), o));
    }

    /// Number of backing chunks currently allocated by this heap (each chunk past the first is 256 KiB).
    #[cfg(test)]
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Drops free slots from `to` (at least `base.len()`) to the end, a chunk at most: the last chunk whole if it
    /// starts at `to` or later, else its part from `to` on. Each slot there must be free, an empty object that owns no
    /// memory, so it is forgotten rather than dropped (as in `put`). Returns how many slots went.
    fn drop_free_tail(&mut self, to: usize) -> usize {
        let base = self.base.get().len();
        let to = to.max(base);
        let len = self.len;
        if to >= len {
            return 0;
        }
        let start = base + (self.chunks.len() - 1) * HEAP_CHUNK;
        if self.chunks.len() > 1 && start >= to {
            let chunk = self.chunks.pop().expect("more than one chunk");
            chunk.into_iter().for_each(std::mem::forget);
            self.len = start;
        } else {
            let chunk = self.chunks.last_mut().expect("chunk 0");
            chunk.drain(to - start..).for_each(std::mem::forget);
            self.len = to;
        }
        self.marks.color.truncate(self.len);
        len - self.len
    }

    /// Marks `id` as referenced by a data container without triggering the GC write barrier or cloning `base`.
    #[inline(never)]
    pub(crate) fn mark_contained_id(&mut self, id: Id) {
        let base_len = self.base.get().len();
        if (id as usize) >= base_len {
            let i = id as usize - base_len;
            if let Some(chunk) = self.chunks.get_mut(i >> HEAP_CHUNK_BITS)
                && let Some(obj) = chunk.get_mut(i & HEAP_CHUNK_MASK)
            {
                obj.contained = true;
            }
        }
    }

    #[inline(always)]
    pub(crate) fn mark_contained(&mut self, v: Value) {
        if let Value::Obj(id) = v {
            self.mark_contained_id(id);
        }
    }

    #[inline(never)]
    pub(crate) fn mark_contained_slice(&mut self, vals: &[Value]) {
        let base_len = self.base.get().len();
        for v in vals {
            if let Value::Obj(id) = *v
                && (id as usize) >= base_len
            {
                let i = id as usize - base_len;
                if let Some(chunk) = self.chunks.get_mut(i >> HEAP_CHUNK_BITS)
                    && let Some(obj) = chunk.get_mut(i & HEAP_CHUNK_MASK)
                {
                    obj.contained = true;
                }
            }
        }
    }

    /// Marks every object of the run as contained, for a restored state: nothing says which of them it holds.
    pub(crate) fn mark_all_contained(&mut self) {
        for o in self.chunks.iter_mut().flatten() {
            o.contained = true;
        }
    }

    #[inline(always)]
    pub(crate) fn is_contained(&self, id: Id) -> bool {
        let base_len = self.base.get().len();
        if (id as usize) < base_len {
            return true;
        }
        let i = id as usize - base_len;
        self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK].contained
    }

    /// Traces object `i` as it is, before a write, unless it is black already.
    #[cold]
    #[inline(never)]
    fn barrier(&mut self, i: usize) {
        let m = &mut self.marks;
        if !matches!(m.color.get(i), Some(&WHITE | &GREY)) {
            return;
        }
        // In a run with weak tables, marking sees the object again: it may be a table, or a key values wait for.
        if self.weak && m.color[i] == WHITE {
            m.grey.push(i as Id);
        }
        m.color[i] = BLACK;
        // Objects are greyed here; strings, cells and atoms wait for the next step.
        let o = {
            let base = self.base.get();
            match base.get(i) {
                Some(o) => o,
                None => {
                    let i = i - base.len();
                    &self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]
                }
            }
        };
        crate::reach::children(o, &mut |r| match r {
            Ref::Obj(id) => {
                if m.color.get(id as usize) == Some(&WHITE) {
                    m.color[id as usize] = GREY;
                    m.grey.push(id);
                }
            }
            _ => m.pending.push(r),
        });
    }

    /// Deletes the entries of the live `WeakMap`s and `WeakSet`s whose keys marking did not reach, `CHUNK` slots
    /// at a time from where the last step stopped, until the work reaches `budget`. Returns whether all are swept.
    ///
    /// Marking is over, so no table changes colour, and what the program adds meanwhile has a black key: an entry
    /// inserted behind the sweep is kept, and deletes and compaction keep the logical position it resumes from.
    fn sweep_weak(&mut self, weak: &mut Weak, budget: usize) -> bool {
        let chunk = if stress() { STRESS_CHUNK } else { CHUNK };
        let color = std::mem::take(&mut self.marks.color);
        let (mut at, mut pos) = weak.at;
        let mut work = 0;
        while let Some(&id) = weak.tables.get(at)
            && work < budget
        {
            let n = match &mut self.slot_mut(id as usize).kind {
                Kind::WeakMap(m) | Kind::WeakSet(m) if color.get(id as usize) == Some(&BLACK) => {
                    let live = m.live;
                    let n = m.sweep_weak(&mut pos, chunk.min(budget - work), |k| {
                        color.get(k as usize) == Some(&BLACK)
                    });
                    // A delete is a lookup in the table's index, far from the slot.
                    work += (live - m.live) * WEAK_DELETE;
                    if n == 0 {
                        work += m.compact_within(chunk);
                    }
                    n
                }
                _ => 0,
            };
            work += n.max(1);
            if n == 0 {
                (at, pos) = (at + 1, 0);
            }
        }
        self.marks.color = color;
        weak.at = (at, pos);
        at >= weak.tables.len()
    }
}

impl Index<usize> for Heap {
    type Output = Obj;

    #[cfg_attr(not(debug_assertions), inline(always))]
    fn index(&self, i: usize) -> &Obj {
        self.slot(i)
    }
}

impl IndexMut<usize> for Heap {
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn index_mut(&mut self, i: usize) -> &mut Obj {
        if self.marking {
            self.barrier(i);
        }
        self.slot_mut(i)
    }
}

/// The collector's state for objects and cells; strings keep theirs in `Strings::gc`.
pub struct Gc {
    phase: Phase,
    /// An allocation at this length takes the cold path.
    pub(crate) obj_limit: usize,
    pub(crate) cell_limit: usize,
    free: Vec<Id>,
    cell_free: Vec<u32>,
    cell_color: Vec<u8>,
    /// Slots in use at which the next cycle starts.
    trigger: usize,
    /// Slots in use when marking ended, less what the sweep freed since: the live data the next threshold is set from.
    /// What the program allocates during the sweep is left out, so this cycle's floating garbage does not raise it.
    live: usize,
    /// Allocations not yet paid for with collector work.
    debt: usize,
    /// A step is due at the next safe point.
    requested: bool,
    /// The collector set `suspend_wanted` to reach a safe point; nobody else wants the run to stop.
    owns_suspend: bool,
    obj_sweep: (usize, usize),
    cell_sweep: (usize, usize),
    /// The cycle's last stage after a spike, while it runs (`Vm::gc_trim`).
    trim: Option<Box<Trim>>,
    /// The weak tables the cycle reached, from the first.
    weak: Option<Box<Weak>>,
    /// The freed slots allocations reuse while `Vm::making_builtins` records them.
    made: Option<Vec<Id>>,
}

/// The cycle's last stage when the sweep left the heap much larger than the run needs (`Vm::gc_sparse`): it frees
/// the empty run of slots at the heap's end, a few chunks a step, and rebuilds the free list lowest slot last, so
/// allocations reuse the lowest slots first and the slots at the end empty out for a later cycle. Ids never move.
/// The program allocates meanwhile, and every free slot is in exactly one of three places: the sweep's list
/// (`old[front..back]`, which it takes from the front, the lowest first as the sweep freed them), the rebuilt list
/// (`Gc::free`) or the run at the end (`lo..hi`).
struct Trim {
    old: Vec<Id>,
    front: usize,
    back: usize,
    /// Slots `lo..hi` are free and on neither list; `hi` is the heap's end, unless the program pushed past it, which
    /// it does only once the run is empty.
    lo: usize,
    hi: usize,
    /// The run may still grow down: its lowest slot isn't known yet.
    scanning: bool,
    /// Free slots, wherever they are.
    free: usize,
}

impl Trim {
    /// A free slot for an allocation: from the sweep's list, then the rebuilt one, then the bottom of the run, which
    /// then stops growing. `old`'s entries below the run that are still free are the ones nobody took.
    fn take(&mut self, free: &mut Vec<Id>, color: &[u8]) -> Option<Id> {
        while self.front < self.back {
            let id = self.old[self.front];
            self.front += 1;
            if (id as usize) < self.lo && color[id as usize] == FREE {
                self.free -= 1;
                return Some(id);
            }
        }
        let id = match free.pop() {
            Some(id) => id,
            None if self.lo < self.hi => {
                self.scanning = false;
                self.lo += 1;
                (self.lo - 1) as Id
            }
            None => return None,
        };
        self.free -= 1;
        Some(id)
    }
}

impl Gc {
    pub fn new() -> Gc {
        Gc {
            phase: Phase::Idle,
            obj_limit: first_limit(),
            cell_limit: first_limit(),
            free: Vec::new(),
            cell_free: Vec::new(),
            cell_color: Vec::new(),
            trigger: first_limit(),
            live: 0,
            debt: 0,
            requested: false,
            owns_suspend: false,
            obj_sweep: (0, 0),
            cell_sweep: (0, 0),
            trim: None,
            weak: None,
            made: None,
        }
    }

    /// Free object slots, wherever they are.
    fn free_len(&self) -> usize {
        self.trim.as_ref().map_or(self.free.len(), |t| t.free)
    }

    #[cfg(feature = "gc-stats")]
    pub(crate) fn free_counts(&self) -> (usize, usize) {
        (self.free_len(), self.cell_free.len())
    }

    /// Records the freed slots allocations reuse from now on, until `made` returns them; the record in progress, if
    /// any, waits meanwhile.
    pub(crate) fn record_made(&mut self) -> Option<Vec<Id>> {
        self.made.replace(Vec::new())
    }

    pub(crate) fn made(&mut self, outer: Option<Vec<Id>>) -> Vec<Id> {
        std::mem::replace(&mut self.made, outer).unwrap_or_default()
    }

    /// Someone other than the collector asks the run to stop.
    pub(crate) fn disown_suspend(&mut self) {
        self.owns_suspend = false;
    }

    pub(crate) fn owns_suspend(&self) -> bool {
        self.owns_suspend
    }
}

/// The collector's state for strings, made on the first write to it, which comes once a run passes its first
/// threshold: a short run allocates none. Until then it reads as an idle collector's.
#[derive(Clone, Default)]
pub struct LazyStrGc(Option<Box<StrGc>>);

static IDLE: StrGc = StrGc::new();

impl Deref for LazyStrGc {
    type Target = StrGc;

    fn deref(&self) -> &StrGc {
        self.0.as_deref().unwrap_or(&IDLE)
    }
}

impl DerefMut for LazyStrGc {
    fn deref_mut(&mut self) -> &mut StrGc {
        self.0.get_or_insert_with(|| Box::new(StrGc::new()))
    }
}

/// The collector's state for strings, kept in `Strings` so its allocation paths can reach it.
#[derive(Clone)]
pub struct StrGc {
    phase: Phase,
    pub(crate) free: Vec<StrId>,
    color: Vec<u8>,
    /// Allocations not yet paid for; the VM reads it, as strings cannot ask for a safe point themselves.
    debt: usize,
    /// The VM should look at the debt or the threshold.
    pub(crate) wanted: bool,
    sweep: (usize, usize),
    /// Freed atoms, whose ids the interner reuses.
    pub(crate) atom_free: Vec<Atom>,
    /// The atoms the sweep looks at: those made after the fresh runtime and before marking ended.
    atom_sweep: (usize, usize),
    /// Per shared buffer as of the cycle's start: whether a live string points into it.
    grow_live: Vec<bool>,
    /// Retired short-string buffers: their surviving strings are copied out at the sweep.
    retired: Vec<bool>,
    pub(crate) grow_free: Vec<usize>,
}

impl StrGc {
    const fn new() -> StrGc {
        StrGc {
            phase: Phase::Idle,
            free: Vec::new(),
            color: Vec::new(),
            debt: 0,
            wanted: false,
            sweep: (0, 0),
            atom_free: Vec::new(),
            atom_sweep: (0, 0),
            grow_live: Vec::new(),
            retired: Vec::new(),
            grow_free: Vec::new(),
        }
    }
}

impl Strings {
    /// `new_grow` at the index of a dropped buffer, which the current cycle must keep.
    #[cold]
    #[inline(never)]
    pub(crate) fn reuse_grow(&mut self, s: String) -> usize {
        let gc = &mut *self.gc;
        let g = gc.grow_free.pop().unwrap_or_default();
        if let Some(l) = gc.grow_live.get_mut(g) {
            *l = true;
        }
        if let Some(r) = gc.retired.get_mut(g) {
            *r = false;
        }
        self.grow[g] = s;
        g
    }

    /// `push` past the limit: counts the debt, and gives a freed slot for a string whose text is in shared buffer
    /// `grow`, coloured for the cycle in progress, or `None` to push it at the end.
    #[cold]
    #[inline(never)]
    pub(crate) fn push_slow(&mut self, grow: u32) -> Option<StrId> {
        let gc = &mut self.gc;
        gc.debt += 1;
        gc.wanted = true;
        if gc.phase != Phase::Idle
            && let Some(l) = gc.grow_live.get_mut(grow as usize)
        {
            *l = true;
        }
        let id = gc.free.pop()?;
        gc.color[id as usize] = reused_color(gc.phase, id as usize, gc.sweep.0, BLACK);
        Some(id)
    }

    /// Frees string `i`, or keeps it for the next cycle, copying it out of a retired buffer. Returns the work done.
    fn sweep_str(&mut self, i: usize) -> usize {
        match self.gc.color[i] {
            WHITE => {
                self.gc.color[i] = FREE;
                // Text in a shared buffer frees nothing.
                let work = if self.bufs[i].grow == NO_GROW {
                    FREE_WORK
                } else {
                    1
                };
                self.release(i);
                self.gc.free.push(i as StrId);
                1 + work
            }
            BLACK => {
                self.gc.color[i] = WHITE;
                let g = self.bufs[i].grow as usize;
                if self.gc.retired.get(g) != Some(&true) {
                    return 1;
                }
                self.own_text(i);
                1 + FREE_WORK
            }
            _ => 1,
        }
    }

    /// Starts a cycle: colours for what was made since the last one, and a fresh short-string buffer once it is large.
    /// The fresh runtime's strings, below `base`, are never swept, so their buffers stay.
    fn start_cycle(&mut self, base: usize) {
        let gc = &mut self.gc;
        gc.phase = Phase::Mark;
        self.gc_limit = 0;
        gc.color.resize(self.bufs.len(), WHITE);
        gc.grow_live.clear();
        gc.grow_live.resize(self.grow.len(), false);
        gc.retired.resize(self.grow.len(), false);
        for b in &self.bufs[..base.min(self.bufs.len())] {
            if let Some(l) = self.gc.grow_live.get_mut(b.grow as usize) {
                *l = true;
            }
        }
        let g = self.arena;
        if g != NO_GROW && self.grow[g as usize].len() >= ARENA_RETIRE {
            self.arena = NO_GROW;
            self.gc.retired[g as usize] = true;
        }
    }

    /// Frees atom `a` if its string was not reached, before the string itself is swept. Returns the work done.
    fn sweep_atom(&mut self, a: usize) -> usize {
        let s = self.atom_str[a] as usize;
        if self.gc.color.get(s) != Some(&WHITE) {
            return 1;
        }
        // Out of the table for the lookup, which reads the text in it.
        let mut map = std::mem::take(&mut self.map);
        map.remove(self.get(s as StrId));
        self.map = map;
        self.atom_str[a] = NO_ATOM;
        self.atom_index[a] = u32::MAX;
        self.gc.atom_free.push(a as Atom);
        1 + FREE_WORK
    }

    /// `insert_atom` past the limit: at a freed atom's id if there is one, and surviving the cycle in progress.
    #[cold]
    #[inline(never)]
    pub(crate) fn insert_atom_slow(&mut self, s: Cow<'static, str>, id: StrId) -> Atom {
        let index = crate::value::index_of_key(&s).unwrap_or(u32::MAX);
        let a = match self.gc.atom_free.pop() {
            Some(a) => {
                self.atom_str[a as usize] = id;
                self.atom_index[a as usize] = index;
                a
            }
            None => {
                self.atom_str.push(id);
                self.atom_index.push(index);
                (self.atom_str.len() - 1) as Atom
            }
        };
        self.map.insert(s, a);
        self.shade_atom(a)
    }

    /// A saved run's freed atom, restored as a free id.
    pub(crate) fn free_atom_slot(&mut self) {
        let a = self.atom_str.len() as Atom;
        self.atom_str.push(NO_ATOM);
        self.atom_index.push(u32::MAX);
        self.gc.atom_free.push(a);
        self.gc_limit = 0;
    }

    /// The interner's barrier: an atom it gives out while a cycle runs survives the cycle, as the string of a new one
    /// does. While sweeping, it needs it only until both the atoms' sweep, which runs first, and the strings' have
    /// passed it.
    #[cold]
    #[inline(never)]
    pub(crate) fn shade_atom(&mut self, a: Atom) -> Atom {
        let id = self.atom_str[a as usize] as usize;
        let gc = &mut *self.gc;
        let unswept = match gc.phase {
            Phase::Idle => false,
            Phase::Mark => true,
            Phase::Sweep => a as usize >= gc.atom_sweep.0 || id >= gc.sweep.0,
        };
        if !unswept || gc.color.get(id) != Some(&WHITE) {
            return a;
        }
        gc.color[id] = BLACK;
        let g = self.bufs[id].grow as usize;
        if gc.retired.get(g) != Some(&true)
            && let Some(l) = gc.grow_live.get_mut(g)
        {
            *l = true;
        }
        a
    }

    /// Marks string `id` black during marking (idempotent), keeping its non-retired shared buffer live.
    pub(crate) fn mark_str(&mut self, id: StrId) {
        let i = id as usize;
        let gc = &mut *self.gc;
        if gc.color.get(i) != Some(&WHITE) {
            return;
        }
        gc.color[i] = BLACK;
        let g = self.bufs[i].grow as usize;
        if gc.retired.get(g) != Some(&true)
            && let Some(l) = gc.grow_live.get_mut(g)
        {
            *l = true;
        }
    }

    /// Drops every shared buffer no live string points into, except the short strings' current one.
    fn end_cycle(&mut self) {
        for g in 0..self.gc.grow_live.len() {
            if self.gc.grow_live[g] || g == self.arena as usize || self.grow[g].capacity() == 0 {
                continue;
            }
            self.grow[g] = String::new();
            self.gc.retired[g] = false;
            self.gc.grow_free.push(g);
        }
        self.gc.phase = Phase::Idle;
    }

    /// Gives string `i` text of its own, out of its shared buffer.
    fn own_text(&mut self, i: usize) {
        let text = self.get(i as StrId).to_owned();
        let b = &mut self.bufs[i];
        b.s = std::borrow::Cow::Owned(text);
        b.set_own();
    }

    /// Drops a freed string's text.
    fn release(&mut self, i: usize) {
        if let Some(w) = self.bufs[i].wtf_index() {
            self.wtf[w] = Box::default();
        }
        self.bufs[i] = StrBuf::empty();
    }
}

/// The colour of a reused slot: what the cycle in progress makes survives it. While sweeping, a slot the sweep
/// already passed stays white for the next cycle.
fn reused_color(phase: Phase, id: usize, swept_to: usize, marked: u8) -> u8 {
    match phase {
        Phase::Idle => WHITE,
        Phase::Mark => marked,
        Phase::Sweep if id < swept_to => WHITE,
        Phase::Sweep => BLACK,
    }
}

/// Traces from roots and grey objects, with the colours taken out of the VM so the VM can be read meanwhile.
struct Marker<'v> {
    vm: &'v Vm,
    marks: Marks,
    cells: Vec<u8>,
    strs: Vec<u8>,
    grow_live: Vec<bool>,
    weak: Option<Box<Weak>>,
    work: usize,
}

impl Marker<'_> {
    fn mark(&mut self, r: Ref) {
        self.work += 1;
        match r {
            Ref::Obj(id) => {
                let m = &mut self.marks;
                if let Some(c) = m.color.get_mut(id as usize)
                    && *c == WHITE
                {
                    *c = GREY;
                    m.grey.push(id);
                }
            }
            Ref::Str(s) => self.mark_str(s),
            // An atom lives as long as its string; the fresh runtime's are never swept.
            Ref::Atom(a) => {
                if let Some(s) = self.vm.atoms.atom_str.get(a as usize) {
                    self.mark_str(*s);
                }
            }
            Ref::Cell(c) => {
                if let Some(k) = self.cells.get_mut(c as usize)
                    && *k == WHITE
                {
                    *k = BLACK;
                    match self.vm.cells[c as usize].get() {
                        Value::Big(id) if !crate::builtins::bigint::on_heap(id) => {}
                        Value::Obj(id) | Value::Big(id) => self.mark(Ref::Obj(id)),
                        Value::Str(s) => self.mark_str(s),
                        _ => {}
                    }
                }
            }
        }
    }

    fn mark_str(&mut self, s: StrId) {
        if let Some(c) = self.strs.get_mut(s as usize)
            && *c == WHITE
        {
            *c = BLACK;
            let g = self.vm.atoms.bufs[s as usize].grow as usize;
            // A retired buffer's strings are copied out at the sweep, so they do not keep it.
            if self.vm.atoms.gc.retired.get(g) != Some(&true)
                && let Some(l) = self.grow_live.get_mut(g)
            {
                *l = true;
            }
        }
    }

    /// Marks what the barrier reached, then, until the work reaches `budget` or nothing is left: traces grey objects,
    /// marks the values released by their keys and scans the live `WeakMap`s' entries (`ephemerons`). Returns whether
    /// nothing is left.
    fn propagate(&mut self, budget: usize) -> bool {
        for r in std::mem::take(&mut self.marks.pending) {
            self.mark(r);
        }
        if self.vm.heap.weak {
            self.trace::<true>(budget)
        } else {
            self.trace::<false>(budget)
        }
    }

    /// `propagate`'s loop, made twice: with `WEAK`, for a run that has made weak tables, and without, for one that has
    /// made none, which traces as it did before weak tables were (`reach::bulk_of`).
    fn trace<const WEAK: bool>(&mut self, budget: usize) -> bool {
        let vm = self.vm;
        while self.work < budget {
            let next = self
                .marks
                .resume
                .take()
                .or_else(|| self.marks.grey.pop().map(|id| (id, 0)));
            let Some((id, from)) = next else {
                if self.ephemerons(budget) {
                    continue;
                }
                return true;
            };
            // Black already when the barrier traced it, which in a run with weak tables queued it for this.
            if self.marks.color[id as usize] != GREY {
                if WEAK && from == 0 {
                    self.traced(id, &vm.heap[id as usize]);
                }
                continue;
            }
            let o = &vm.heap[id as usize];
            if from == 0 {
                self.work += 1;
                if WEAK {
                    self.traced(id, o);
                }
                crate::reach::head(o, &mut |r| self.mark(r));
            }
            let len = crate::reach::bulk_len_of::<WEAK>(o);
            let to = from + if stress() { STRESS_CHUNK } else { CHUNK };
            self.work += to.min(len).saturating_sub(from);
            crate::reach::bulk_of::<WEAK>(o, from, to, &mut |r| self.mark(r));
            if to < len {
                self.marks.resume = Some((id, to));
                continue;
            }
            self.marks.color[id as usize] = BLACK;
        }
        let m = &self.marks;
        m.grey.is_empty()
            && m.resume.is_none()
            && m.pending.is_empty()
            && self.weak.as_deref().is_none_or(Weak::done)
    }

    /// Object `id` was traced, in a run with weak tables: the values waiting for it are released to be marked, and if
    /// it is a table, marking scans it and `SweepWeak` sweeps it.
    #[inline(always)]
    fn traced(&mut self, id: Id, o: &Obj) {
        if let Some(w) = self.weak.as_deref_mut()
            && !w.waiting.is_empty()
        {
            w.release(id);
        }
        if matches!(o.kind, Kind::WeakMap(_) | Kind::WeakSet(_)) {
            self.reached_weak(id);
        }
    }

    #[cold]
    #[inline(never)]
    fn reached_weak(&mut self, id: Id) {
        self.weak.get_or_insert_default().tables.push(id);
    }

    fn mark_val(&mut self, v: Value) {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(id) => self.work += 1,
            Value::Obj(id) | Value::Big(id) => self.mark(Ref::Obj(id)),
            Value::Str(s) => self.mark(Ref::Str(s)),
            _ => self.work += 1,
        }
    }

    /// With nothing grey: marks a value its key released, or else scans the next part of a live `WeakMap`. Returns
    /// whether there was either to do. Out of line, so the loop that traces objects stays as it is without weak tables.
    #[inline(never)]
    fn ephemerons(&mut self, budget: usize) -> bool {
        let Some(w) = self.weak.as_deref_mut() else {
            return false;
        };
        if let Some(n) = w.released.pop() {
            let (v, next) = w.parked[n as usize - 1];
            if next != 0 {
                w.released.push(next);
            }
            self.mark_val(v);
            return true;
        }
        if w.at.0 < w.tables.len() {
            self.scan_weak(budget);
            return true;
        }
        false
    }

    /// Scans up to `CHUNK` entries of the next live `WeakMap` (Hayes's ephemerons): an entry whose key is marked
    /// marks its value, and one whose key is white parks the value under the key (`Marks::waiting`), which releases it
    /// once it is traced. Marking an entry's value waits for its key, so a value only reachable through its own key
    /// is not kept, and every entry is looked at once: a chain of entries, each value the next one's key, takes time in
    /// proportion to its length in whatever order the entries are.
    ///
    /// The scan goes by logical position, which deletes and compaction keep, so the program may change the map
    /// between steps. An entry it adds or overwrites behind the scan holds a key and value the program had: marked
    /// or reachable in the snapshot, or new and black. One it deletes needs nothing: a value the program read from a
    /// `WeakMap` was shaded then (`Vm::gc_shade_value`).
    fn scan_weak(&mut self, budget: usize) {
        let vm = self.vm;
        let Some(w) = self.weak.as_deref() else {
            return;
        };
        let (at, mut pos) = w.at;
        let id = w.tables[at];
        let chunk = if stress() { STRESS_CHUNK } else { CHUNK };
        let n = match &vm.heap[id as usize].kind {
            Kind::WeakMap(m) => m.scan(&mut pos, chunk.min(budget - self.work), |k, v| {
                self.ephemeron(k, v)
            }),
            _ => 0,
        };
        self.work += n.max(1);
        if let Some(w) = self.weak.as_deref_mut() {
            w.at = if n == 0 { (at + 1, 0) } else { (at, pos) };
        }
    }

    fn ephemeron(&mut self, k: Value, v: Value) {
        let parks = match v {
            Value::Obj(_) | Value::Str(_) => true,
            Value::Big(id) => crate::builtins::bigint::on_heap(id),
            _ => false,
        };
        if !parks {
            return;
        }
        let Value::Obj(key) = k else {
            self.mark_val(k);
            return self.mark_val(v);
        };
        let color = &self.marks.color;
        let (Some(&WHITE), Some(w)) = (color.get(key as usize), self.weak.as_deref_mut()) else {
            return self.mark_val(v);
        };
        if w.waiting.is_empty() {
            // Zeroed, so the allocator hands out untouched pages: no step pays for the whole heap.
            w.waiting = vec![0; color.len()];
        }
        let Some(first) = w.waiting.get_mut(key as usize) else {
            return self.mark_val(v);
        };
        w.parked.push((v, *first));
        *first = w.parked.len() as u32;
    }

    fn roots(&mut self) {
        crate::reach::roots(self.vm, &mut |r| self.mark(r));
    }
}

impl Vm {
    /// `alloc` at its limit: a freed slot for the object, coloured for the cycle in progress, or `None` to push it
    /// at the end. The object stays with `alloc`: passing it to this out-of-line function made every allocation build
    /// it in memory first.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_alloc(&mut self) -> Option<Id> {
        self.gc.debt += 1;
        let phase = self.gc.phase;
        let id = match self.gc.trim.as_deref_mut() {
            None => self.gc.free.pop(),
            Some(t) => t.take(&mut self.gc.free, &self.heap.marks.color),
        };
        match id {
            Some(id) => {
                self.heap.marks.color[id as usize] =
                    reused_color(phase, id as usize, self.gc.obj_sweep.0, BLACK);
                if let Some(made) = &mut self.gc.made {
                    made.push(id);
                }
                if let Some(m) = self.heap_meter.as_deref_mut() {
                    m.debt += crate::heap::OBJECT_BYTES;
                }
            }
            None => {
                if self.heap.len() >= MAX_OBJECTS {
                    self.out_of_memory();
                }
                // Past the sweep's end, so the sweep never sees it.
                match phase {
                    Phase::Mark => self.heap.marks.color.push(BLACK),
                    Phase::Sweep => self.heap.marks.color.push(WHITE),
                    Phase::Idle => {}
                }
            }
        }
        self.gc_poll();
        id
    }

    /// The BigInt interner's barrier, as `shade_atom` is the strings': a BigInt it gives out again while a cycle runs
    /// survives the cycle. It holds no references, so it is black at once.
    #[inline]
    pub(crate) fn gc_shade_big(&mut self, id: Id) {
        let i = id as usize;
        let unswept = match self.gc.phase {
            Phase::Idle => false,
            Phase::Mark => true,
            Phase::Sweep => i >= self.gc.obj_sweep.0 && i < self.gc.obj_sweep.1,
        };
        if unswept && self.heap.marks.color.get(i) == Some(&WHITE) {
            self.heap.marks.color[i] = BLACK;
        }
    }

    /// Shades an atom stored into VM root tables during an active GC cycle.
    #[inline]
    pub(crate) fn gc_shade_atom(&mut self, a: Atom) {
        if self.gc.phase != Phase::Idle {
            self.atoms.shade_atom(a);
        }
    }

    /// A new closure cell at its limit, as `gc_alloc` does for objects.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_new_cell(&mut self) -> u64 {
        self.gc.debt += 1;
        let c = match self.gc.cell_free.pop() {
            Some(c) => {
                self.cells[c as usize] = Slot::UNINIT;
                let color = reused_color(self.gc.phase, c as usize, self.gc.cell_sweep.0, BLACK);
                self.gc.cell_color[c as usize] = color;
                c as u64
            }
            None => {
                self.cells.push(Slot::UNINIT);
                self.cells.len() as u64 - 1
            }
        };
        self.gc_poll();
        c
    }

    /// A new `WeakMap` or `WeakSet`: from now on marking looks for weak tables; one made while marking is black
    /// already, so marking scans it and `SweepWeak` sweeps it.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_new_weak(&mut self, id: Id) {
        self.heap.weak = true;
        if self.heap.marking {
            self.gc.weak.get_or_insert_default().tables.push(id);
        }
    }

    /// Shades a value (from a cell write or a `WeakMap` read) while marking so it survives the cycle.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_shade_value(&mut self, v: Value) {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(id) => {}
            Value::Obj(id) | Value::Big(id) => {
                if self.heap.marks.color.get(id as usize) == Some(&WHITE) {
                    self.heap.marks.color[id as usize] = GREY;
                    self.heap.marks.grey.push(id);
                }
            }
            Value::Str(s) => self.atoms.mark_str(s),
            _ => {}
        }
    }

    /// The barrier of cells: the value a write to cell `c` overwrites while marking survives the cycle.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_cell_write(&mut self, c: usize) {
        let Some(v) = self.cells.get(c) else {
            return;
        };
        self.gc_shade_value(v.get());
    }

    /// Decides whether a step is due, from the allocation paths and the fuel check; otherwise sets the room left
    /// before the next cycle as the arenas' limits.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_poll(&mut self) {
        self.atoms.gc.wanted = false;
        if self.gc.phase != Phase::Idle {
            if stress() || self.gc.debt + self.atoms.gc.debt >= STEP {
                self.gc_request();
            }
            return;
        }
        let used = self.gc_used();
        if used >= self.gc.trigger {
            self.gc.obj_limit = 0;
            self.gc.cell_limit = 0;
            self.atoms.gc_limit = 0;
            self.gc_request();
            return;
        }
        // Each arena may take a third of the room before the next look, so together they never overshoot it.
        let room = (self.gc.trigger - used) / 3;
        let limit = |len: usize, free: bool| if free { 0 } else { len + room };
        self.gc.obj_limit = limit(self.heap.len(), !self.gc.free.is_empty()).min(MAX_OBJECTS);
        self.gc.cell_limit = limit(self.cells.len(), !self.gc.cell_free.is_empty());
        let strings_free = !self.atoms.gc.free.is_empty() || !self.atoms.gc.atom_free.is_empty();
        self.atoms.gc_limit = limit(self.atoms.bufs.len(), strings_free);
    }

    fn gc_request(&mut self) {
        self.gc.requested = true;
        if !self.suspend_wanted {
            self.suspend_wanted = true;
            self.gc.owns_suspend = true;
        }
    }

    /// Slots in use: every object, cell and string not on a free list.
    pub(crate) fn gc_used(&self) -> usize {
        self.heap.len() - self.gc.free_len() + self.cells.len() - self.gc.cell_free.len()
            + self.atoms.bufs.len()
            - self.atoms.gc.free.len()
    }

    /// A step of the cycle's last stage after a spike (`Trim`), within `budget`; whether the stage is done. It looks
    /// for the run of free slots at the heap's end first, then rebuilds the free list from the sweep's, and frees
    /// the run's chunks as it goes, `TRIM_CHUNKS` at most a step.
    fn gc_trim(&mut self, budget: usize) -> bool {
        let floor = self.snapshot_base.heap.max(self.heap.base.get().len());
        let Gc { trim, free, .. } = &mut self.gc;
        let t = trim.as_deref_mut().expect("a trim in progress");
        let color = &self.heap.marks.color;
        let mut work = 0;
        if t.hi != self.heap.len() {
            t.scanning = false;
        }
        while t.scanning && work < budget {
            if t.lo > floor && color[t.lo - 1] == FREE {
                t.lo -= 1;
                work += 1;
            } else {
                t.scanning = false;
            }
        }
        if !t.scanning {
            // Room for what this step can move at once, rather than growing the list a little at a time.
            free.reserve((budget / (1 + MOVE_WORK)).min(t.back - t.front));
            while t.back > t.front && work < budget {
                t.back -= 1;
                let id = t.old[t.back];
                if (id as usize) < t.lo && color[id as usize] == FREE {
                    free.push(id);
                    work += MOVE_WORK;
                }
                work += 1;
            }
            // What was moved goes back to the system as it goes, not all at once at the end.
            t.old.truncate(t.back);
            t.old.shrink_to(t.back);
        }
        let mut chunks = 0;
        while t.hi == self.heap.len() && chunks < TRIM_CHUNKS {
            // A chunk at a time, and the part of the last one left only once the run is whole.
            let whole = self.heap.chunks.len() > 1
                && self.heap.base.get().len() + (self.heap.chunks.len() - 1) * HEAP_CHUNK >= t.lo;
            if !whole && (t.scanning || t.back > t.front) {
                break;
            }
            let gone = self.heap.drop_free_tail(t.lo);
            if gone == 0 {
                break;
            }
            if let Some(m) = self.heap_meter.as_deref_mut() {
                m.on_heap_truncate(t.hi, self.heap.len());
            }
            t.hi = self.heap.len();
            t.free -= gone;
            chunks += 1;
        }
        if t.scanning || t.back > t.front || (t.hi == self.heap.len() && t.lo < t.hi) {
            return false;
        }
        *trim = None;
        let color = &mut self.heap.marks.color;
        if color.capacity() > HEAP_CHUNK && color.len() * 4 <= color.capacity() {
            color.shrink_to(color.len().max(HEAP_CHUNK));
        }
        if free.capacity() > HEAP_CHUNK && free.len() * 4 <= free.capacity() {
            free.shrink_to(free.len().max(HEAP_CHUNK));
        }
        true
    }

    /// Whether the objects in use and twice the room the next cycle leaves (`gc.trigger`) fit below the heap's last
    /// chunk: the heap is that much larger than the run needs, after a spike, which a normal cycle never leaves, so
    /// the trailing chunks can be freed rather than filled again.
    fn gc_sparse(&self) -> bool {
        let chunks = self.heap.chunks.len();
        chunks > 1
            && self.heap.len() - self.gc.free_len() + 2 * self.gc.live.max(FLOOR)
                <= self.heap.base.get().len() + (chunks - 1) * HEAP_CHUNK
    }

    /// Whether a conversion replay or native JSON walk currently holds unrooted values in Rust locals.
    #[inline]
    fn gc_busy(&self) -> bool {
        self.replay_meter.is_some()
            || !self.replay.is_empty()
            || self.convert_req.is_some()
            || self.json_walk != 0
    }

    /// A safe point the run reached with `suspend_wanted` set: takes a collection step if one is due. Returns whether
    /// the collector alone wanted the stop, so the run goes on.
    pub(crate) fn gc_point(&mut self) -> bool {
        if self.gc.requested && !self.gc_busy() {
            self.gc.requested = false;
            self.gc_step();
        }
        if !self.gc.owns_suspend {
            return false;
        }
        if !self.gc.requested {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
        true
    }

    /// The run stopped to wait for the host: collects now, a whole cycle, if it has made enough since its last one
    /// (`IDLE_ROOM`) and is small enough for that to be quick (`IDLE_MAX`).
    pub(crate) fn gc_idle(&mut self) {
        if self.gc_busy() || stress() {
            return;
        }
        let used = self.gc_used();
        if used > IDLE_MAX {
            return;
        }
        if self.gc.phase == Phase::Idle && used < self.gc.live + IDLE_ROOM.max(self.gc.live / 2) {
            return;
        }
        loop {
            self.gc.debt = MAX_WORK;
            self.gc_step();
            if self.gc.phase == Phase::Idle {
                break;
            }
        }
        // A step the cycle had asked for is done with it.
        self.gc.requested = false;
        if self.gc.owns_suspend {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
    }

    /// Runs exit GC work at the end of `LiveSession::enter`.
    ///
    /// Normal low-allocation entries (`used < gc.trigger`) take at most one bounded incremental
    /// step using the same `IDLE_MAX` / `IDLE_ROOM` thresholds as [`Self::gc_idle`]. When an
    /// entry pushes usage past `gc.trigger` while in-frame GC was suppressed, this paces through
    /// the accumulated allocation debt so sustained burst loops cannot outrun collection and hit
    /// `MAX_OBJECTS` / `MAX_STRINGS`. When live arena occupancy reaches 75% of either hard cap,
    /// it finishes a collection cycle directly.
    pub(crate) fn gc_live_exit(&mut self, used_before: usize) {
        if self.gc_busy() {
            return;
        }
        // Pure-Rust `HostCtx::string` loops bypass `gc_alloc` and JS fuel checks, setting only
        // `atoms.gc.wanted`; poll here so string-only sessions stay paced.
        if self.atoms.gc.wanted {
            self.gc_poll();
        }
        if stress() {
            if self.gc.requested {
                self.gc_point();
            }
            return;
        }
        let used = self.gc_used();
        let near_cap = |vm: &Vm| {
            (vm.heap.len() >= MAX_OBJECTS * 3 / 4
                && vm.heap.len() - vm.gc.free_len() >= MAX_OBJECTS * 3 / 4)
                || vm.atoms.at_limit(MAX_STRINGS * 3 / 4)
        };
        if near_cap(self) && (self.gc.phase != Phase::Idle || used >= self.gc.live + IDLE_ROOM) {
            let was_running = self.gc.phase != Phase::Idle;
            self.gc_finish_cycle();
            if was_running && near_cap(self) {
                self.gc_finish_cycle();
            }
            return;
        }
        if used >= self.gc.trigger {
            let mut stepped = false;
            if self.gc.phase == Phase::Idle {
                // `gc_start` zeroes `gc.debt`; carry only this entry's excess burst past the
                // first step so idle free-list reuse across earlier quiet frames never causes a
                // spurious stop-the-world stall when crossing `trigger`.
                let burst = used.saturating_sub(used_before);
                self.gc.requested = false;
                self.gc_step();
                stepped = true;
                if self.gc.phase != Phase::Idle && burst >= 2 * STEP {
                    self.gc.debt = burst - STEP;
                }
            }
            while self.gc.phase != Phase::Idle && self.gc.debt + self.atoms.gc.debt >= STEP {
                self.gc.requested = false;
                self.gc_step();
                stepped = true;
            }
            if !stepped && self.gc.phase != Phase::Idle && (self.gc.requested || used <= IDLE_MAX) {
                self.gc.requested = false;
                self.gc_step();
            }
            self.gc_clear_suspend_if_idle();
            return;
        }
        if self.gc.requested {
            self.gc_point();
        } else if used <= IDLE_MAX
            && (self.gc.phase != Phase::Idle
                || used >= self.gc.live + IDLE_ROOM.max(self.gc.live / 2))
        {
            self.gc_run_step();
        }
    }

    fn gc_run_step(&mut self) {
        self.gc.requested = false;
        self.gc_step();
        self.gc_clear_suspend_if_idle();
    }

    fn gc_clear_suspend_if_idle(&mut self) {
        if !self.gc.requested && self.gc.owns_suspend {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
    }

    /// Whether `v` refers to a heap object or string that is already freed or doomed to be swept
    /// by the current GC cycle (white in `SweepWeak`, or white ahead of the sweep cursor in
    /// `Sweep`). Live slots behind the sweep cursor (already reset to `WHITE`) or allocated past
    /// the sweep end are NOT doomed.
    pub(crate) fn gc_is_doomed(&self, v: Value) -> bool {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(id) => false,
            Value::Obj(id) | Value::Big(id) => {
                let i = id as usize;
                if i >= self.heap.len() {
                    return true;
                }
                let Some(&c) = self.heap.marks.color.get(i) else {
                    return false;
                };
                if c == FREE {
                    return true;
                }
                if c != WHITE {
                    return false;
                }
                match self.gc.phase {
                    Phase::Idle => false,
                    Phase::Mark => !self.heap.marking && i >= self.snapshot_base.heap,
                    Phase::Sweep => i >= self.gc.obj_sweep.0 && i < self.gc.obj_sweep.1,
                }
            }
            Value::Str(s) => {
                let i = s as usize;
                if i >= self.atoms.bufs.len() {
                    return true;
                }
                let Some(&c) = self.atoms.gc.color.get(i) else {
                    return false;
                };
                if c == FREE {
                    return true;
                }
                if c != WHITE {
                    return false;
                }
                match self.atoms.gc.phase {
                    Phase::Idle => false,
                    Phase::Mark => !self.heap.marking && i >= self.snapshot_base.bufs,
                    Phase::Sweep => i >= self.atoms.gc.sweep.0 && i < self.atoms.gc.sweep.1,
                }
            }
            _ => false,
        }
    }

    /// Runs one bounded incremental GC step when a cycle is running or due and the VM is not busy.
    pub(crate) fn gc_step_bounded(&mut self) {
        if self.gc_busy() {
            return;
        }
        if self.atoms.gc.wanted {
            self.gc_poll();
        }
        if self.gc.phase == Phase::Idle && !self.gc.requested && self.gc_used() < self.gc.trigger {
            return;
        }
        self.gc_run_step();
    }

    /// Finishes any in-progress GC cycle and runs one complete
    /// `Idle -> Mark -> SweepWeak -> Sweep -> Trim -> Idle` cycle, when the VM is not busy.
    pub(crate) fn gc_collect_full(&mut self) {
        if self.gc_busy() {
            return;
        }
        if self.gc.phase != Phase::Idle {
            self.gc_finish_cycle();
        }
        self.gc_finish_cycle();
    }

    #[cfg(test)]
    pub(crate) fn gc_start_for_test(&mut self) {
        if self.gc.phase != Phase::Idle {
            self.gc_finish_cycle();
        }
        self.gc_start();
    }

    #[cfg(test)]
    pub(crate) fn gc_step_one_for_test(&mut self) -> bool {
        self.gc.debt = 1;
        self.gc_step();
        self.gc.phase == Phase::Idle
    }

    #[cfg(test)]
    pub(crate) fn gc_in_sweep_past(&self, id: Id) -> bool {
        self.gc.phase == Phase::Sweep && (id as usize) < self.gc.obj_sweep.0
    }

    fn gc_finish_cycle(&mut self) {
        loop {
            self.gc.debt = MAX_WORK;
            self.gc_step();
            if self.gc.phase == Phase::Idle {
                break;
            }
        }
        self.gc.requested = false;
        if self.gc.owns_suspend {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
    }

    /// Whether a step is due, for the host stop.
    pub(crate) fn gc_pending(&self) -> bool {
        self.gc.requested
    }

    fn gc_step(&mut self) {
        #[cfg(feature = "gc-stats")]
        let started = crate::time::Instant::now();
        let debt = self.gc.debt + self.atoms.gc.debt;
        let budget = if stress() {
            (debt * MUL).max(STRESS_WORK)
        } else {
            (debt * MUL).clamp(STEP * MUL, MAX_WORK)
        };
        let left = debt.saturating_sub(budget / MUL);
        self.gc.debt = left;
        self.atoms.gc.debt = 0;
        match self.gc.phase {
            Phase::Idle => self.gc_start(),
            Phase::Mark if self.heap.marking => self.gc_mark(budget),
            Phase::Mark => self.gc_sweep_weak(budget),
            Phase::Sweep => self.gc_sweep(budget),
        }
        if self.gc.phase != Phase::Idle && (stress() || self.gc.debt >= STEP) {
            self.gc_request();
        }
        #[cfg(feature = "gc-stats")]
        self.record_pause(started.elapsed().as_nanos() as u64);
    }

    /// Idle → Mark: colours for what was made since the last cycle, then the roots and the fresh runtime's objects.
    fn gc_start(&mut self) {
        // What was allocated while idle reused freed slots; this cycle pays for none of it.
        self.gc.debt = 0;
        self.gc.phase = Phase::Mark;
        self.gc.obj_limit = 0;
        self.gc.cell_limit = 0;
        self.gc.weak = None;
        self.heap.marks.color.resize(self.heap.len(), WHITE);
        self.gc.cell_color.resize(self.cells.len(), WHITE);
        self.atoms.start_cycle(self.snapshot_base.bufs);
        self.heap.marking = true;
        let base = self.snapshot_base.heap.min(self.heap.len());
        for id in 0..base {
            self.heap.marks.color[id] = GREY;
            self.heap.marks.grey.push(id as Id);
        }
        self.with_marker(|m| m.roots());
    }

    fn gc_mark(&mut self, budget: usize) {
        if !self.with_marker(|m| m.propagate(budget)) {
            return;
        }
        // `SweepWeak` follows, in the same phase, if marking reached weak tables. The values still parked wait for keys
        // marking did not reach: their entries go then. Each list holds plain values, so dropping it is a free.
        self.heap.marking = false;
        let Some(w) = self.gc.weak.as_deref_mut() else {
            return self.start_sweep();
        };
        w.waiting = Vec::new();
        w.parked = Vec::new();
        w.at = (0, 0);
    }

    fn gc_sweep_weak(&mut self, budget: usize) {
        let Some(mut weak) = self.gc.weak.take() else {
            return self.start_sweep();
        };
        let done = self.heap.sweep_weak(&mut weak, budget);
        self.gc.weak = Some(weak);
        if done {
            self.start_sweep();
        }
    }

    fn start_sweep(&mut self) {
        self.gc.weak = None;
        self.gc.live = self.gc_used();
        self.gc.phase = Phase::Sweep;
        self.atoms.gc.phase = Phase::Sweep;
        let base = self.snapshot_base;
        self.gc.obj_sweep = (base.heap, self.heap.len());
        self.gc.cell_sweep = (base.cells, self.gc.cell_color.len());
        self.atoms.gc.sweep = (base.bufs, self.atoms.gc.color.len());
        self.atoms.gc.atom_sweep = (base.atoms, self.atoms.atom_str.len());
    }

    /// Runs `f` with the colours taken out of the VM, then puts them back.
    fn with_marker<R>(&mut self, f: impl FnOnce(&mut Marker) -> R) -> R {
        let marks = std::mem::take(&mut self.heap.marks);
        let cells = std::mem::take(&mut self.gc.cell_color);
        let strs = std::mem::take(&mut self.atoms.gc.color);
        let grow_live = std::mem::take(&mut self.atoms.gc.grow_live);
        let weak = self.gc.weak.take();
        let mut m = Marker {
            vm: self,
            marks,
            cells,
            strs,
            grow_live,
            weak,
            work: 0,
        };
        let r = f(&mut m);
        let Marker {
            marks,
            cells,
            strs,
            grow_live,
            weak,
            ..
        } = m;
        self.gc.weak = weak;
        self.heap.marks = marks;
        self.gc.cell_color = cells;
        self.atoms.gc.color = strs;
        self.atoms.gc.grow_live = grow_live;
        r
    }

    /// Frees white slots from where the sweep stopped, objects first, then cells, then strings.
    /// Drops reclaimed `LiveSession` local closures only after all GC bookkeeping finishes so a
    /// panicking user `Drop` impl cannot leave collector invariants half-updated.
    fn gc_sweep(&mut self, budget: usize) {
        let reclaimed_locals = self.gc_sweep_inner(budget);
        if !reclaimed_locals.is_empty() {
            crate::live_session::reclaim_local_fns(&reclaimed_locals);
        }
    }

    fn gc_sweep_inner(&mut self, budget: usize) -> Vec<(u64, u32, u32)> {
        #[cfg(feature = "gc-stats")]
        self.publish_stats();
        let mut work = 0;
        let free = self.gc.free_len() + self.gc.cell_free.len() + self.atoms.gc.free.len();
        // Atoms go first, while their strings' texts are still there to find them by.
        let (mut at, end) = self.atoms.gc.atom_sweep;
        while at < end && work < budget {
            work += self.atoms.sweep_atom(at);
            at += 1;
        }
        self.atoms.gc.atom_sweep.0 = at;
        let (mut at, end) = self.gc.obj_sweep;
        let freed_objs = self.gc.free.len();
        let mut reclaimed_locals: Vec<(u64, u32, u32)> = Vec::new();
        while at < end && work < budget {
            work += 1;
            match self.heap.marks.color[at] {
                WHITE => {
                    self.heap.marks.color[at] = FREE;
                    if let Some(ids) = self.object_ids.get_mut().as_deref_mut() {
                        ids.forget(at as Id);
                    }
                    match &self.heap[at].kind {
                        Kind::BigInt(n) => {
                            self.bigints.forget(at as Id, n);
                        }
                        Kind::Native {
                            f,
                            data: Value::Num(index),
                            ..
                        } if std::ptr::fn_addr_eq(
                            *f,
                            crate::host::host_native as crate::vm::NativeFn,
                        ) =>
                        {
                            let idx = *index as usize;
                            if *index >= 0.0
                                && let Some(entry) = self.host.functions.get_mut(idx)
                                && entry.reclaimable
                            {
                                entry.reclaimable = false;
                                entry.label = String::new();
                                let old =
                                    std::mem::replace(&mut entry.f, crate::host::Callee::Reclaimed);
                                if let crate::host::Callee::Local {
                                    live_id,
                                    slot,
                                    generation,
                                } = old
                                {
                                    if let Some(live) = self.live.as_deref_mut() {
                                        live.fn_free.push(idx);
                                    }
                                    reclaimed_locals.push((live_id, slot, generation));
                                }
                            }
                        }
                        _ => {}
                    }
                    *self.heap.slot_mut(at) = Obj::new(None, Kind::Ordinary);
                    self.gc.free.push(at as Id);
                    work += FREE_WORK;
                }
                BLACK => self.heap.marks.color[at] = WHITE,
                _ => {}
            }
            at += 1;
        }
        self.gc.obj_sweep.0 = at;
        if self.gc.free.len() > freed_objs && !self.lazy_builtins.is_empty() {
            let color = &self.heap.marks.color;
            self.lazy_builtins
                .retain(|&id| color.get(id as usize) != Some(&FREE));
        }
        let (mut at, end) = self.gc.cell_sweep;
        while at < end && work < budget {
            work += 1;
            match self.gc.cell_color[at] {
                WHITE => {
                    self.gc.cell_color[at] = FREE;
                    self.cells[at] = Slot::UNDEF;
                    self.gc.cell_free.push(at as u32);
                }
                BLACK => self.gc.cell_color[at] = WHITE,
                _ => {}
            }
            at += 1;
        }
        self.gc.cell_sweep.0 = at;
        let (mut at, end) = self.atoms.gc.sweep;
        while at < end && work < budget {
            work += self.atoms.sweep_str(at);
            at += 1;
            self.atoms.gc.sweep.0 = at;
        }
        self.gc.live -=
            self.gc.free_len() + self.gc.cell_free.len() + self.atoms.gc.free.len() - free;
        if work >= budget {
            return reclaimed_locals;
        }
        if self.gc.trim.is_none() && self.gc_sparse() {
            let old = std::mem::take(&mut self.gc.free);
            self.gc.trim = Some(Box::new(Trim {
                front: 0,
                back: old.len(),
                lo: self.heap.len(),
                hi: self.heap.len(),
                scanning: true,
                free: old.len(),
                old,
            }));
        }
        if self.gc.trim.is_some() && !self.gc_trim(budget - work) {
            return reclaimed_locals;
        }
        self.atoms.end_cycle();
        self.gc.phase = Phase::Idle;
        self.gc.trigger = if stress() {
            0
        } else {
            self.gc.live + self.gc.live.max(FLOOR)
        };
        self.gc_poll();
        reclaimed_locals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    use crate::host::RunHost;
    use crate::snapshot::Base;
    use crate::strings::Strings;

    /// Objects enough that, once they die, the heap is larger than the next cycles need (`Vm::gc_sparse`).
    const SPIKE: usize = HEAP_CHUNK * 40;

    /// Steps until the collector is idle again.
    fn finish_cycle(vm: &mut Vm) {
        loop {
            vm.gc.debt = MAX_WORK;
            vm.gc_step();
            if vm.gc.phase == Phase::Idle {
                break;
            }
        }
        vm.gc.requested = false;
    }

    /// Finishes the cycle in progress, if any, then runs a whole one.
    fn collect_full(vm: &mut Vm) {
        if vm.gc.phase != Phase::Idle {
            finish_cycle(vm);
        }
        finish_cycle(vm);
    }

    /// One step, as `gc_point` takes it, if a cycle runs or is due.
    fn step_once(vm: &mut Vm) -> bool {
        if vm.gc.phase == Phase::Idle && !vm.gc.requested && vm.gc_used() < vm.gc.trigger {
            return false;
        }
        vm.gc.requested = false;
        vm.gc.debt = vm.gc.debt.max(STEP);
        vm.gc_step();
        true
    }

    #[test]
    fn free_tail_goes_a_chunk_at_a_time_and_keeps_chunk_0() {
        let mut heap = Heap::with_capacity(16);
        let len = HEAP_CHUNK * 3 + 500;
        for _ in 0..len {
            heap.push(Obj::new(None, Kind::Ordinary));
        }
        heap.marks.color.resize(len, FREE);
        assert_eq!(heap.chunk_count(), 4);
        assert_eq!(heap.drop_free_tail(100), 500);
        assert_eq!(heap.drop_free_tail(100), HEAP_CHUNK);
        assert_eq!(heap.drop_free_tail(100), HEAP_CHUNK);
        assert_eq!((heap.len(), heap.chunk_count()), (HEAP_CHUNK, 1));
        assert_eq!(heap.drop_free_tail(100), HEAP_CHUNK - 100);
        assert_eq!(heap.drop_free_tail(100), 0);
        assert_eq!(heap.drop_free_tail(0), 100);
        assert_eq!(
            (heap.len(), heap.chunk_count(), heap.marks.color.len()),
            (0, 1, 0)
        );
        // It grows again past a chunk's end.
        for _ in 0..HEAP_CHUNK + 10 {
            heap.push(Obj::new(None, Kind::Ordinary));
        }
        assert_eq!((heap.len(), heap.chunk_count()), (HEAP_CHUNK + 10, 2));
        let _ = &heap[heap.len() - 1];
    }

    #[test]
    fn gc_full_and_incremental_cycles_reclaim_transient_spike_chunks() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);
        let base_len = vm.heap.len();
        assert_eq!(vm.heap.chunk_count(), 1);

        // Quiet heap below trigger: stepping does nothing when not in stress mode.
        if !stress() {
            assert!(!step_once(&mut vm));
        }

        // Transient spike spanning multiple 256 KiB chunks, with nothing rooted.
        for _ in 0..(SPIKE + 128) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() > 40);

        collect_full(&mut vm);
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.heap.len(), base_len);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(vm.gc.free.is_empty());

        // Trigger a cycle via allocation past FIRST, then step incrementally until Idle.
        for _ in 0..SPIKE {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() > 2);

        let mut steps = 0usize;
        assert!(step_once(&mut vm));
        steps += 1;
        while vm.gc.phase != Phase::Idle {
            assert!(step_once(&mut vm));
            steps += 1;
        }
        assert!(
            steps >= 3,
            "expected multi-step incremental cycle, got {steps}"
        );
        assert_eq!(vm.heap.len(), base_len);
        assert_eq!(vm.heap.chunk_count(), 1);
    }

    #[test]
    fn trim_keeps_lower_holes_and_shrinks_buffers() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);

        // Allocate a low-index unrooted object (becomes a hole), a low-index rooted object, then a trailing spike.
        let hole_id = vm.alloc(Obj::new(None, Kind::Ordinary));
        let live_id = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(live_id));
        for _ in 0..(SPIKE + 256) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() >= 5);

        collect_full(&mut vm);
        assert_eq!(vm.heap.len(), live_id as usize + 1);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert_eq!(vm.gc.free, [hole_id]);
        // Peak capacities from the spike are shrunk even though one lower hole was retained.
        assert!(
            vm.gc.free.capacity() <= HEAP_CHUNK,
            "gc.free capacity not shrunk: {}",
            vm.gc.free.capacity()
        );
        assert!(
            vm.heap.marks.color.capacity() <= HEAP_CHUNK,
            "marks.color capacity not shrunk: {}",
            vm.heap.marks.color.capacity()
        );

        // Next allocation reuses the retained lower hole, then subsequent allocations cross chunk boundaries cleanly.
        let reused = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert_eq!(reused, hole_id);
        for _ in 0..(HEAP_CHUNK + 16) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert_eq!(vm.heap.chunk_count(), 2);
        let _ = &vm.heap[live_id as usize];
        vm.pop();
    }

    #[test]
    fn free_list_is_rebuilt_lowest_first_only_when_trailing_chunks_can_empty() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);

        // A normal cycle, half of a few chunks surviving, leaves the free list in sweep order.
        let mut keep = Vec::new();
        for i in 0..HEAP_CHUNK * 3 {
            let id = vm.alloc(Obj::new(None, Kind::Ordinary));
            if i % 2 == 0 {
                keep.push(Value::Obj(id));
            }
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(keep)));
        vm.push(Value::Obj(holder));
        collect_full(&mut vm);
        assert!(vm.gc.free.is_sorted());
        vm.pop();

        // A spike, then an object made after it, which pins the last chunk.
        for _ in 0..SPIKE {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let tail = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(tail));
        collect_full(&mut vm);
        assert_eq!(vm.heap.len(), tail as usize + 1);
        assert!(vm.gc.free.is_sorted_by(|a, b| a > b));

        // Once it dies, what the run made meanwhile is in the lowest slots, so the next cycle frees the chunks.
        vm.pop();
        let low = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert!((low as usize) < HEAP_CHUNK);
        vm.push(Value::Obj(low));
        collect_full(&mut vm);
        assert_eq!(vm.heap.len(), low as usize + 1);
        assert_eq!(vm.heap.chunk_count(), 1);
        vm.pop();
    }

    const CODE: &str = "return 1";

    /// A VM as a run of `CODE` starts, which a snapshot of it restores into.
    fn program_vm() -> (Vm, String) {
        let mut atoms = Strings::fresh();
        let Ok(program) = crate::run::compile(CODE, &mut atoms, CODE.len()) else {
            panic!("compiles");
        };
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), atoms);
        vm.setup();
        crate::builtins::ensure_program(&mut vm, &program);
        crate::host::install(&mut vm, &program.globals);
        vm.snapshot_base = Base::of(&vm);
        (vm, crate::snapshot::bytecode_hash(&program))
    }

    /// 100 small arrays `[i]` in an array on the stack, then a spike that dies; steps until the trim has freed some
    /// chunks and has more to free.
    fn trimming() -> (Vm, String) {
        let (mut vm, hash) = program_vm();
        let items = (0..100)
            .map(|i| Value::Obj(vm.alloc(Obj::new(None, Kind::Array(vec![Value::Num(i as f64)])))))
            .collect();
        let holder = vm.alloc(Obj::new(None, Kind::Array(items)));
        vm.push(Value::Obj(holder));
        for _ in 0..SPIKE {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let chunks = vm.heap.chunk_count();
        while vm.gc.trim.is_none() || vm.heap.chunk_count() == chunks {
            vm.gc.debt = MAX_WORK;
            vm.gc_step();
        }
        assert!(vm.gc.trim.is_some() && vm.heap.chunk_count() > 1);
        (vm, hash)
    }

    /// The 100 arrays `trimming` keeps are there, each with its number.
    fn kept(vm: &Vm) -> bool {
        let Some(Value::Obj(holder)) = vm.stack.last().map(|s| s.get()) else {
            return false;
        };
        let Kind::Array(items) = &vm.heap[holder as usize].kind else {
            return false;
        };
        items.len() == 100
            && items.iter().enumerate().all(|(i, v)| match v {
                Value::Obj(id) => matches!(
                    &vm.heap[*id as usize].kind,
                    Kind::Array(n) if matches!(n[..], [Value::Num(x)] if x == i as f64)
                ),
                _ => false,
            })
    }

    #[test]
    fn a_trim_step_frees_a_few_chunks_while_the_program_allocates() {
        let (mut vm, _) = trimming();
        let mut made = std::collections::HashSet::new();
        while vm.gc.trim.is_some() {
            for _ in 0..STEP {
                let id = vm.alloc(Obj::new(None, Kind::Array(vec![Value::Num(-1.0)])));
                assert!(made.insert(id), "slot {id} given out twice");
                vm.push(Value::Obj(id));
            }
            let chunks = vm.heap.chunk_count();
            vm.gc.debt = MAX_WORK;
            vm.gc_step();
            assert!(chunks - vm.heap.chunk_count() <= TRIM_CHUNKS);
        }
        assert!(vm.gc.phase == Phase::Idle);
        assert!(made.iter().all(|&id| (id as usize) < vm.heap.len()));
        let mut stack = vm.stack.len();
        while stack > 0 && matches!(vm.stack[stack - 1].get(), Value::Obj(id) if made.contains(&id))
        {
            stack -= 1;
        }
        assert_eq!(vm.stack.len() - stack, made.len());
        vm.stack.truncate(stack);
        assert!(kept(&vm));
        // What it made took the lowest slots, below the holder's array and the run at the end it freed.
        assert!(vm.heap.len() <= vm.snapshot_base.heap + 101 + made.len());
    }

    #[test]
    fn a_run_saved_while_it_trims_resumes() {
        let (mut vm, hash) = trimming();
        let saved = crate::snapshot::capture(
            &vm,
            &crate::snapshot::Capture {
                code: CODE,
                active: std::time::Duration::ZERO,
                carried: Default::default(),
            },
        );
        let Ok(saved) = saved else {
            panic!("the run could not be saved");
        };
        let state = crate::snapshot::from_bytes(&crate::snapshot::to_bytes(&saved)).expect("reads");
        let (mut resumed, _) = program_vm();
        crate::snapshot::restore(&mut resumed, &state, &hash).expect("restores");
        assert_eq!(resumed.heap.len(), vm.heap.len());
        assert!(kept(&resumed));
        // The resumed run collects the freed slots it was saved with, and frees their chunks.
        collect_full(&mut resumed);
        assert_eq!(resumed.heap.chunk_count(), 1);
        assert!(kept(&resumed));
        // And the run it was saved from finishes its trim.
        finish_cycle(&mut vm);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(kept(&vm));
    }

    #[test]
    fn heap_meter_stays_accurate_across_spike_and_truncate_cycles() {
        let limits = Limits {
            max_heap_bytes: Some(512 * 1024),
            ..Limits::default()
        };
        let mut vm = Vm::new(RunHost::bare(), limits, Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);
        vm.start_heap_meter(false, false);
        let base_len = vm.heap.len();

        // Repeated transient spikes followed by full GC + truncation stay under the heap cap.
        for _ in 0..3 {
            for _ in 0..(SPIKE + 128) {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            assert!(vm.heap.chunk_count() >= 3);
            collect_full(&mut vm);
            assert_eq!(vm.heap.len(), base_len);
            assert_eq!(vm.heap.chunk_count(), 1);
            vm.heap_point(0);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
        }

        // After truncation resets `HeapMeter::objects`, live allocations past the cap are charged and caught.
        let mut items = Vec::with_capacity(10_000);
        for _ in 0..10_000 {
            items.push(Value::Obj(vm.alloc(Obj::new(None, Kind::Ordinary))));
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(items)));
        vm.push(Value::Obj(holder));
        vm.heap_point(0);
        assert!(
            matches!(
                vm.fatal,
                Some((crate::DiagnosticKind::MemoryLimitExceeded, _))
            ),
            "expected MemoryLimitExceeded after live growth post-truncation, got {:?}",
            vm.fatal
        );
        vm.pop();
    }

    fn test_vm() -> Vm {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = crate::snapshot::Base::of(&vm);
        vm
    }

    #[test]
    fn max_strings_reuses_free_slots() {
        let mut vm = test_vm();
        let base = vm.snapshot_base.bufs;
        let cap_target = 16_384;
        // Fill bufs to `cap_target` with freed slots at the tail, leaving only a few live.
        vm.atoms.bufs.resize(cap_target, StrBuf::empty());
        vm.atoms.gc.color.resize(cap_target, WHITE);
        let free_start = base + 8;
        for i in free_start..cap_target {
            vm.atoms.gc.color[i] = FREE;
            vm.atoms.gc.free.push(i as StrId);
        }
        vm.atoms.gc_limit = 0;
        assert_eq!(vm.atoms.bufs.len(), cap_target);
        assert!(!vm.atoms.at_limit(cap_target));
        assert!(vm.atoms.at_limit(free_start));

        // Allocating via string_val, string_of_str, concat_strs and string_of(Num) reuses free slots cleanly.
        let s1 = vm.string_val("hello".to_owned());
        let s2 = vm.string_of_str("world");
        let (Value::Str(id1), Value::Str(id2)) = (s1, s2) else {
            panic!("expected strings");
        };
        let s3 = vm.concat_strs(&[id1, id2]);
        let n_id = vm.string_of(&Value::Num(12345.0)).unwrap();
        let id3 = match s3 {
            Value::Str(id) => id,
            _ => panic!("expected string"),
        };
        assert!(vm.fatal.is_none());
        assert_eq!(vm.atoms.get(id1), "hello");
        assert_eq!(vm.atoms.get(id2), "world");
        assert_eq!(vm.atoms.get(id3), "helloworld");
        assert_eq!(vm.atoms.get(n_id), "12345");
        assert_eq!(vm.atoms.bufs.len(), cap_target);
    }

    #[test]
    fn repeated_string_shading_during_marking_does_not_grow_pending() {
        let mut vm = test_vm();
        let s = vm.string_val("cached_string_value".to_owned());
        let Value::Str(sid) = s else {
            panic!("expected string");
        };
        vm.gc_start();
        assert!(vm.heap.marking);
        assert_eq!(vm.atoms.gc.color[sid as usize], WHITE);
        let pending_before = vm.heap.marks.pending.len();
        for _ in 0..10_000 {
            vm.gc_shade_value(s);
        }
        assert_eq!(vm.atoms.gc.color[sid as usize], BLACK);
        assert_eq!(vm.heap.marks.pending.len(), pending_before);
    }

    /// Two thirds of the keys of a `WeakMap` die, their values pointing back at them; the rest stay, with a
    /// reverse-ordered chain kept by its first key. The run saves at `pause`; resumed, it churns entries whose keys
    /// die and reports what it finds at `probe`. `DEAD` adds entries whose keys die with no safe point after them,
    /// so no cycle can have deleted them by `pause`, even in the stress mode.
    const WEAK_RESUME: &str = r#"
        function setup() {
          const wm = new WeakMap()
          const ws = new WeakSet()
          const keep = []
          for (let i = 0; i < 300; i++) {
            const k = { i }
            wm.set(k, { v: i, self: k, text: "t" + i })
            ws.add(k)
            if (i % 3 === 0) keep.push(k)
          }
          const ks = []
          for (let i = 0; i < 50; i++) ks.push({ c: i })
          wm.set(ks[49], { end: 1 })
          for (let i = 49; i > 0; i--) wm.set(ks[i - 1], ks[i])
          return [wm, ws, keep, ks[0]]
        }
        const [wm, ws, keep, head] = setup()
        DEAD
        await pause()
        function churn() {
          for (let r = 0; r < 3000; r++) {
            wm.set({ r }, [r])
            ws.add({ r })
            for (let j = 0; j < 20; j++) [j]
          }
        }
        churn()
        let bad = 0
        for (const k of keep) {
          const v = wm.get(k)
          if (v.v !== k.i || v.self !== k || v.text !== "t" + k.i || !ws.has(k)) bad++
        }
        let n = 0
        let k = head
        while (wm.has(k)) {
          k = wm.get(k)
          n++
        }
        await probe(JSON.stringify([keep.length, bad, n, k.end]))
    "#;

    /// `pause` waits for good in the run that saves and returns at once in the resumed one; `probe` keeps what it
    /// gets and waits for good.
    fn weak_runtime(resumed: bool, seen: Arc<Mutex<Option<String>>>) -> crate::Runtime {
        use crate::{HostFunction, HostValue};
        crate::Runtime::make().globals(move |_| {
            let seen = seen.clone();
            [
                (
                    "pause",
                    HostFunction::new_async(move |_, _| async move {
                        if !resumed {
                            std::future::pending::<()>().await;
                        }
                        Ok(HostValue::Undefined)
                    })
                    .idempotent(),
                ),
                (
                    "probe",
                    HostFunction::new_async(move |args, _| {
                        if let Some(HostValue::String(s)) = args.first() {
                            *seen.lock().unwrap() = s.as_str().map(str::to_owned);
                        }
                        async {
                            std::future::pending::<()>().await;
                            Ok(HostValue::Undefined)
                        }
                    })
                    .idempotent(),
                ),
            ]
        })
    }

    use std::sync::{Arc, Mutex};

    /// Where in a cycle the run is saved.
    #[derive(Clone, Copy, Debug)]
    enum Stop {
        /// Marking, partway through a `WeakMap`'s entries, with values waiting for their keys.
        MarkScan,
        /// Marking, with values a key released still to mark.
        MarkReleased,
        /// Partway through a table in `SweepWeak`: some dead entries deleted, some not.
        SweepWeak,
        /// Partway through `Sweep`, the weak tables swept.
        Sweep,
    }

    const STOPS: [Stop; 4] = [
        Stop::MarkScan,
        Stop::MarkReleased,
        Stop::SweepWeak,
        Stop::Sweep,
    ];

    fn reached(vm: &Vm, stop: Stop) -> bool {
        let w = vm.gc.weak.as_deref();
        let marking = vm.gc.phase == Phase::Mark && vm.heap.marking;
        match stop {
            Stop::MarkScan => w.is_some_and(|w| {
                marking
                    && w.at.1 > 0
                    && !w.parked.is_empty()
                    && w.tables
                        .get(w.at.0)
                        .is_some_and(|&id| matches!(vm.heap[id as usize].kind, Kind::WeakMap(_)))
            }),
            Stop::MarkReleased => marking && w.is_some_and(|w| !w.released.is_empty()),
            Stop::SweepWeak => {
                vm.gc.phase == Phase::Mark && !vm.heap.marking && w.is_some_and(|w| w.at.1 > 0)
            }
            Stop::Sweep => {
                let (at, end) = vm.gc.obj_sweep;
                vm.gc.phase == Phase::Sweep && at > vm.snapshot_base.heap && at < end
            }
        }
    }

    /// One step of at most `budget` work, whatever the debt.
    fn step(vm: &mut Vm, budget: usize) {
        match vm.gc.phase {
            Phase::Idle => vm.gc_start(),
            Phase::Mark if vm.heap.marking => vm.gc_mark(budget),
            Phase::Mark => vm.gc_sweep_weak(budget),
            Phase::Sweep => vm.gc_sweep(budget),
        }
    }

    /// Ends the cycle in progress, then runs a whole one.
    fn full_cycle(vm: &mut Vm) {
        for _ in 0..2 {
            step(vm, usize::MAX / 2);
            while vm.gc.phase != Phase::Idle {
                step(vm, usize::MAX / 2);
            }
        }
    }

    /// The live entries of the run's `WeakMap` and of its `WeakSet`.
    fn weak_sizes(vm: &Vm) -> (usize, usize) {
        let (mut map, mut set) = (0, 0);
        for o in vm.heap.iter() {
            match &o.kind {
                Kind::WeakMap(m) => map += m.live,
                Kind::WeakSet(m) => set += m.live,
                _ => {}
            }
        }
        (map, set)
    }

    /// A run saved in the middle of each phase that touches weak tables resumes in another process: the live entries
    /// are all there, chain and values, and the next cycle deletes the dead ones. The run that saved goes on just as
    /// well. With `PSYCHOSCRIPT_GC_STRESS=1` the resumed runs collect at every safe point.
    #[test]
    fn weak_maps_resume_from_the_middle_of_a_cycle() {
        if let Some(dir) = std::env::var_os("PSYCHOSCRIPT_TEST_WEAK_RESUME") {
            return resume_saved(std::path::Path::new(&dir));
        }
        let dir = std::env::temp_dir().join(format!("psychoscript-weak-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for stop in STOPS {
            let rt = weak_runtime(false, Arc::default());
            let dead =
                "wm.set({ dead: 1 }, { text: 'dead' + keep.length }); ws.add({});".repeat(20);
            let code = WEAK_RESUME.replace("DEAD", &dead);
            let mut program = rt.program(code.as_str(), &crate::ProgramOptions::new());
            assert!(program.poll_once(), "the run waits at pause");
            let vm = program.vm();
            let (map, set) = weak_sizes(vm);
            assert!(
                map >= 170 && set >= 120,
                "{stop:?}: {map} and {set} entries at pause"
            );
            // The cycle a step or the wait began ends first.
            while vm.gc.phase != Phase::Idle {
                step(vm, usize::MAX / 2);
            }
            let mut steps = 0;
            while !reached(vm, stop) {
                step(
                    vm,
                    if matches!(stop, Stop::MarkReleased) {
                        1
                    } else {
                        4
                    },
                );
                steps += 1;
                assert!(
                    steps < 1_000_000 && (steps == 1 || vm.gc.phase != Phase::Idle),
                    "{stop:?} not reached"
                );
            }
            let bytes = crate::to_bytes(&program.capture());
            std::fs::write(dir.join(format!("{stop:?}")), bytes).unwrap();
            let vm = program.vm();
            full_cycle(vm);
            assert_eq!(weak_sizes(vm), (150, 100), "{stop:?}: the run that saved");
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "collector::tests::weak_maps_resume_from_the_middle_of_a_cycle",
                "--exact",
                "--test-threads=1",
            ])
            .env("PSYCHOSCRIPT_TEST_WEAK_RESUME", &dir)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "resumed in another process:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn resume_saved(dir: &std::path::Path) {
        for stop in STOPS {
            let bytes = std::fs::read(dir.join(format!("{stop:?}"))).unwrap();
            let seen = Arc::new(Mutex::new(None));
            let rt = weak_runtime(true, seen.clone());
            let mut program = rt.resume_bytes(&bytes).unwrap();
            for _ in 0..1000 {
                if seen.lock().unwrap().is_some() {
                    break;
                }
                assert!(program.poll_once(), "{stop:?}: the resumed run ended early");
            }
            assert_eq!(
                seen.lock().unwrap().as_deref(),
                Some("[100,0,50,1]"),
                "{stop:?}: what the resumed run found"
            );
            let vm = program.vm();
            full_cycle(vm);
            assert_eq!(
                weak_sizes(vm),
                (150, 100),
                "{stop:?}: after the resumed run's cycle"
            );
        }
    }

    #[test]
    fn gc_live_exit_is_bounded_reclaims_dead_slots_and_handles_edge_cases() {
        let mut vm = test_vm();

        // Retain 60,000 live objects and establish an exact `gc.live` baseline.
        let live_count = 60_000usize;
        let dead_count = 50_000usize;
        let mut keep = Vec::with_capacity(live_count);
        for _ in 0..live_count {
            keep.push(Value::Obj(vm.alloc(Obj::new(None, Kind::Ordinary))));
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(keep)));
        vm.push(Value::Obj(holder));
        collect_full(&mut vm);
        let expected_live = vm.gc_used();

        if stress() {
            // In stress mode `gc_live_exit` only polls string requests and honors `gc_point`.
            let _ = vm.string_of_str("stress_poll_test");
            vm.atoms.gc.wanted = true;
            vm.gc_live_exit(expected_live);
            assert!(!vm.atoms.gc.wanted);
            vm.pop();
            return;
        }

        // Below `live + max(IDLE_ROOM, live / 2)`: early return leaves GC idle.
        for _ in 0..100 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let low_used = vm.gc_used();
        vm.gc_live_exit(expected_live);
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc_used(), low_used);

        // Add remaining dead slots (~110k total: >= live + live / 2, < trigger, <= IDLE_MAX).
        for _ in 0..(dead_count - 100) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let used = vm.gc_used();
        assert!(used <= IDLE_MAX && used < vm.gc.trigger);
        assert!(vm.gc.phase == Phase::Idle);

        // While `gc_busy()`, `gc_live_exit` returns without starting collection or clearing suspend.
        vm.json_walk = 1;
        vm.gc_live_exit(used);
        assert!(vm.gc.phase == Phase::Idle);
        vm.json_walk = 0;

        // Collector-owned suspend request clears cleanly after a single incremental start step.
        vm.gc_request();
        assert!(vm.gc.owns_suspend && vm.suspend_wanted);
        vm.gc_live_exit(used);
        assert!(
            vm.gc.phase != Phase::Idle,
            "single gc_live_exit should advance incrementally instead of finishing the whole cycle"
        );
        assert!(!vm.gc.requested);
        assert!(!vm.gc.owns_suspend);
        assert!(!vm.suspend_wanted);

        // Mid-cycle `debt >= 768` consumes MAX_WORK/MUL (512) and re-arms `gc_request()`.
        vm.gc.debt = 768;
        vm.gc.requested = false;
        vm.gc_live_exit(used);
        assert!(vm.gc.phase != Phase::Idle);
        assert_eq!(vm.gc.debt, 256);
        assert!(vm.gc.requested);
        assert!(vm.gc.owns_suspend);
        assert!(vm.suspend_wanted);

        // `atoms.gc.debt` must not be inflated by a redundant `gc.debt.max(STEP)`:
        // 600 - 512 = 88 (< STEP), so `gc.requested` must clear rather than re-arming.
        vm.gc.debt = 0;
        vm.atoms.gc.debt = 600;
        vm.gc.requested = false;
        vm.gc_live_exit(used);
        assert_eq!(vm.gc.debt, 88);
        assert!(!vm.gc.requested);
        assert!(!vm.gc.owns_suspend);
        assert!(!vm.suspend_wanted);

        // An externally owned `suspend_wanted` flag must remain untouched across `gc_live_exit`.
        vm.suspend_wanted = true;
        let mut steps = 3usize;
        while vm.gc.phase != Phase::Idle {
            vm.gc_live_exit(used);
            steps += 1;
            assert!(steps < 1_000, "gc_live_exit did not converge to Idle");
        }
        assert!(
            steps >= 5,
            "expected multi-step incremental idle cycle, got {steps}"
        );
        assert_eq!(
            vm.gc_used(),
            expected_live,
            "expected all {dead_count} dead slots to be reclaimed"
        );
        assert!(!vm.gc.requested);
        assert!(!vm.gc.owns_suspend);
        assert!(
            vm.suspend_wanted,
            "external suspend_wanted must be preserved"
        );
        vm.suspend_wanted = false;

        // Above `IDLE_MAX` but below `trigger` with no request: early return leaves GC idle.
        let mut big = Vec::with_capacity(IDLE_MAX - live_count + 1_024);
        for _ in 0..(IDLE_MAX - live_count + 1_024) {
            big.push(Value::Obj(vm.alloc(Obj::new(None, Kind::Ordinary))));
        }
        let big_holder = vm.alloc(Obj::new(None, Kind::Array(big)));
        vm.push(Value::Obj(big_holder));
        collect_full(&mut vm);
        let big_used = vm.gc_used();
        assert!(big_used > IDLE_MAX && big_used < vm.gc.trigger);
        vm.gc.requested = false;
        vm.gc_live_exit(big_used);
        assert!(
            vm.gc.phase == Phase::Idle,
            "used > IDLE_MAX below trigger without request must stay Idle"
        );
        vm.pop();
        vm.pop();
    }

    #[test]
    fn gc_live_exit_bounds_sustained_object_and_string_bursts_below_half_caps() {
        let mut vm = test_vm();

        // 10,000 transient objects/frame * 200 frames = 2,000,000 (= MAX_OBJECTS).
        for _ in 0..200 {
            let before = vm.gc_used();
            for _ in 0..10_000 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_live_exit(before);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
            assert!(
                vm.heap.len() < MAX_OBJECTS / 2,
                "heap grew past half cap: {}",
                vm.heap.len()
            );
        }

        // 10,000 pure-Rust string allocations/frame * 150 frames = 1,500,000 strings.
        for _ in 0..150 {
            let before = vm.gc_used();
            for _ in 0..10_000 {
                let _ = vm.string_of_str("transient_str");
            }
            vm.gc_live_exit(before);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
            assert!(
                vm.atoms.bufs.len() < MAX_STRINGS / 2,
                "string arena grew past half cap: {}",
                vm.atoms.bufs.len()
            );
        }
    }
}
