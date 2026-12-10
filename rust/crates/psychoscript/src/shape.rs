//! Hidden-class (`Shape`) table for compact, O(1)-indexed JS object properties.
//!
//! Each `Shape` describes an immutable insertion-ordered sequence of `(Atom, flags)` slots for plain
//! data properties (`flags & (ACCESSOR | PENDING_STACK) == 0`, value != `Slot::UNINIT`). Objects
//! sharing the same shape store only `8 B` [`Slot`](crate::value::Slot) values in `Props::Shaped*`
//! while sharing key/flag metadata and any hash index once in `Vm::shapes`.
//!
//! Transitions, total shape count, and total native byte footprint are strictly bounded
//! ([`MAX_SHAPES`], [`MAX_SHAPE_LEN`], [`MAX_TRANSITIONS`], [`MAX_ROOT_TRANSITIONS`],
//! [`MAX_SHAPE_BYTES`]) so polymorphic or adversarial dynamic-key workloads fall back cleanly to
//! `Props::Dict` with bounded `ShapeTable` memory.
//!
//! ## Atom-Reuse Soundness Invariant
//!
//! `ShapeTable` intentionally does **not** root its `Atom`s during GC so dynamic keys on dead
//! objects are still collected. This remains sound when `Strings` frees and reuses dead `Atom` IDs:
//!
//! 1. Every live `Props::Shaped*` object traces every `Atom` in `Shape::slots` (directly via
//!    `reach::bulk_of` during marking and via `Ref::Shape` in `Heap::barrier` -> `Marker::mark`),
//!    so no `Atom` referenced by any live object's `Shape` can be freed.
//! 2. `Shape` descriptors store only `Atom` integer IDs (never string payloads), and live `Atom`s
//!    are bijective with live interned strings. A shape is only entered from `ShapeId::EMPTY` via
//!    transitions on currently-live `Atom`s, so any live object reaching a shape sees exclusively
//!    those live `Atom`s in exact insertion order with a matching `index`.
//! 3. Dead shapes whose `Atom`s were freed are unreachable from any live object until those exact
//!    `Atom` IDs are re-assigned to new live strings and traversed again from `ShapeId::EMPTY`.

use rustc_hash::FxHashMap;

use crate::object::{ACCESSOR, Atom, DEFAULT_FLAGS, PENDING_STACK};

/// Maximum number of properties stored in a single hidden class before falling back to `Dict`.
pub const MAX_SHAPE_LEN: usize = 64;

/// Maximum number of non-empty shapes allocated per VM before falling back to `Dict`.
pub const MAX_SHAPES: usize = 4096;

/// Maximum native heap bytes owned by a VM's [`ShapeTable`] before falling back to `Dict`.
/// Prevents adversarial dynamic-key scripts under tight `Limits::max_heap_bytes` from amplifying
/// unbilled shape-table memory with deep shapes + hash indices.
pub const MAX_SHAPE_BYTES: usize = 512 * 1024;

/// Maximum outgoing transition edges on a non-root shape before falling back to `Dict`.
pub const MAX_TRANSITIONS: usize = 32;

/// Maximum outgoing transition edges from the empty root shape (`ShapeId::EMPTY`) before falling
/// back to `Dict`. Higher than `MAX_TRANSITIONS` so programs with many distinct object-literal
/// shapes all get shapes, while dynamic first-key loops remain strictly bounded.
pub const MAX_ROOT_TRANSITIONS: usize = 512;

/// Slot count above which a shape builds an `FxHashMap<Atom, u16>` shared by all instances.
const SHAPE_INDEX_THRESHOLD: usize = 12;

/// Opaque identifier of a hidden class in a VM's [`ShapeTable`].
/// `ShapeId(0)` is always the empty root shape (`len == 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ShapeId(pub u32);

impl ShapeId {
    pub const EMPTY: ShapeId = ShapeId(0);

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// One immutable hidden-class descriptor inside a [`ShapeTable`].
pub struct Shape {
    /// Ordered `(key, flags)` metadata for every slot `0..slots.len()`.
    pub slots: Box<[(Atom, u8)]>,
    /// Hash lookup index built once `slots.len() > SHAPE_INDEX_THRESHOLD`, shared across all
    /// instances of this shape.
    pub index: Option<Box<FxHashMap<Atom, u16>>>,
    /// Outgoing transition edges `(added_key, added_flags, child_shape)` (capped at
    /// [`MAX_TRANSITIONS`]).
    pub transitions: Vec<(Atom, u8, ShapeId)>,
}

impl Shape {
    #[inline]
    pub fn find(&self, key: Atom) -> Option<usize> {
        if let Some(idx) = &self.index {
            return idx.get(&key).map(|&i| i as usize);
        }
        self.slots.iter().position(|&(k, _)| k == key)
    }
}

/// Per-VM hidden-class table.
///
/// `ShapeId::EMPTY` (`0`) is implicit so a fresh VM allocates zero shape heap bytes until a
/// shaped object is created. Non-empty shape `ShapeId(k)` (`k >= 1`) lives at `shapes[k - 1]`.
#[derive(Default)]
pub struct ShapeTable {
    shapes: Vec<Shape>,
    root_transitions: FxHashMap<(Atom, u8), ShapeId>,
    /// Cached `ShapeId` for `{ value, done }` iterator results (`Vm::iter_result`).
    iter_result: Option<ShapeId>,
    /// O(1)-tracked approximate native heap bytes owned by this table (bounded by
    /// [`MAX_SHAPE_BYTES`]).
    bytes: usize,
}

#[inline]
fn add_vec_growth<T>(bytes: &mut usize, old_cap: usize, new_cap: usize) {
    if new_cap > old_cap {
        *bytes = bytes.saturating_add((new_cap - old_cap).saturating_mul(std::mem::size_of::<T>()));
    }
}

#[inline]
fn add_map_growth<T>(bytes: &mut usize, old_cap: usize, new_cap: usize) {
    if new_cap > old_cap {
        let old_b = crate::mem_stats::hash_table_bytes::<T>(old_cap);
        let new_b = crate::mem_stats::hash_table_bytes::<T>(new_cap);
        *bytes = bytes.saturating_add(new_b.saturating_sub(old_b));
    }
}

impl ShapeTable {
    /// Number of non-empty shapes currently allocated.
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.shapes.len()
    }

    /// Descriptor for a non-empty `ShapeId` (`id.0 != 0`).
    #[inline(always)]
    pub fn get(&self, id: ShapeId) -> &Shape {
        &self.shapes[id.0 as usize - 1]
    }

    /// Number of property slots described by `id` (`0` for `ShapeId::EMPTY`).
    #[inline(always)]
    pub fn len_of(&self, id: ShapeId) -> usize {
        if id.0 == 0 {
            0
        } else {
            self.shapes[id.0 as usize - 1].slots.len()
        }
    }

    /// Ordered `(key, flags)` metadata slice for `id` (empty for `ShapeId::EMPTY`).
    #[inline(always)]
    pub fn slots(&self, id: ShapeId) -> &[(Atom, u8)] {
        if id.0 == 0 {
            &[]
        } else {
            &self.shapes[id.0 as usize - 1].slots
        }
    }

    /// Slot index of `key` in `id`, if present.
    #[inline]
    pub fn find(&self, id: ShapeId, key: Atom) -> Option<usize> {
        if id.0 == 0 {
            None
        } else {
            self.shapes[id.0 as usize - 1].find(key)
        }
    }

    /// `(key, flags)` metadata for slot `idx` of `id`, if in bounds.
    #[inline(always)]
    pub fn slot(&self, id: ShapeId, idx: usize) -> Option<(Atom, u8)> {
        if id.0 == 0 {
            None
        } else {
            self.shapes[id.0 as usize - 1].slots.get(idx).copied()
        }
    }

    /// Conservative lower-bound marginal bytes needed to add a new shape with `new_len` slots.
    #[inline]
    fn estimate_new_shape_bytes(&self, new_len: usize) -> usize {
        let slots_bytes = new_len.saturating_mul(std::mem::size_of::<(Atom, u8)>());
        let index_bytes = if new_len > SHAPE_INDEX_THRESHOLD {
            std::mem::size_of::<FxHashMap<Atom, u16>>()
                .saturating_add(crate::mem_stats::hash_table_bytes::<(Atom, u16)>(new_len))
        } else {
            0
        };
        let shapes_vec_growth = if self.shapes.len() == self.shapes.capacity() {
            self.shapes
                .capacity()
                .max(4)
                .saturating_mul(std::mem::size_of::<Shape>())
        } else {
            0
        };
        slots_bytes
            .saturating_add(index_bytes)
            .saturating_add(shapes_vec_growth)
    }

    /// Transitions from `from` by appending a new plain data property `(key, flags)`.
    /// Returns `None` if `flags` has `ACCESSOR`/`PENDING_STACK` or if any shape-table cap is hit.
    pub fn transition(&mut self, from: ShapeId, key: Atom, flags: u8) -> Option<ShapeId> {
        if flags & (ACCESSOR | PENDING_STACK) != 0 {
            return None;
        }
        if from.0 == 0 {
            if let Some(&child) = self.root_transitions.get(&(key, flags)) {
                return Some(child);
            }
            if self.shapes.len() >= MAX_SHAPES
                || self.root_transitions.len() >= MAX_ROOT_TRANSITIONS
            {
                return None;
            }
            let est = self.estimate_new_shape_bytes(1);
            if self.bytes.saturating_add(est) > MAX_SHAPE_BYTES {
                return None;
            }
            let new_id = ShapeId((self.shapes.len() + 1) as u32);
            let old_shapes_cap = self.shapes.capacity();
            self.shapes.push(Shape {
                slots: Box::new([(key, flags)]),
                index: None,
                transitions: Vec::new(),
            });
            add_vec_growth::<Shape>(&mut self.bytes, old_shapes_cap, self.shapes.capacity());
            self.bytes = self.bytes.saturating_add(std::mem::size_of::<(Atom, u8)>());

            let old_root_cap = self.root_transitions.capacity();
            self.root_transitions.insert((key, flags), new_id);
            add_map_growth::<((Atom, u8), ShapeId)>(
                &mut self.bytes,
                old_root_cap,
                self.root_transitions.capacity(),
            );
            return Some(new_id);
        }

        let parent_idx = from.0 as usize - 1;
        let new_len = {
            let parent = &self.shapes[parent_idx];
            for &(tk, tf, child) in &parent.transitions {
                if tk == key && tf == flags {
                    return Some(child);
                }
            }
            if parent.slots.len() >= MAX_SHAPE_LEN
                || parent.transitions.len() >= MAX_TRANSITIONS
                || self.shapes.len() >= MAX_SHAPES
            {
                return None;
            }
            parent.slots.len() + 1
        };

        let est = self.estimate_new_shape_bytes(new_len);
        if self.bytes.saturating_add(est) > MAX_SHAPE_BYTES {
            return None;
        }

        let mut slots = Vec::with_capacity(new_len);
        slots.extend_from_slice(&self.shapes[parent_idx].slots);
        slots.push((key, flags));
        let index = if slots.len() > SHAPE_INDEX_THRESHOLD {
            let map: FxHashMap<Atom, u16> = slots
                .iter()
                .enumerate()
                .map(|(i, &(k, _))| (k, i as u16))
                .collect();
            Some(Box::new(map))
        } else {
            None
        };
        let slots_bytes = slots
            .len()
            .saturating_mul(std::mem::size_of::<(Atom, u8)>());
        let index_bytes = index.as_ref().map_or(0, |idx| {
            std::mem::size_of::<FxHashMap<Atom, u16>>().saturating_add(
                crate::mem_stats::hash_table_bytes::<(Atom, u16)>(idx.capacity()),
            )
        });

        let new_id = ShapeId((self.shapes.len() + 1) as u32);
        let old_shapes_cap = self.shapes.capacity();
        self.shapes.push(Shape {
            slots: slots.into_boxed_slice(),
            index,
            transitions: Vec::new(),
        });
        add_vec_growth::<Shape>(&mut self.bytes, old_shapes_cap, self.shapes.capacity());
        self.bytes = self
            .bytes
            .saturating_add(slots_bytes)
            .saturating_add(index_bytes);

        let old_trans_cap = self.shapes[parent_idx].transitions.capacity();
        self.shapes[parent_idx]
            .transitions
            .push((key, flags, new_id));
        let new_trans_cap = self.shapes[parent_idx].transitions.capacity();
        add_vec_growth::<(Atom, u8, ShapeId)>(&mut self.bytes, old_trans_cap, new_trans_cap);
        Some(new_id)
    }

    /// Cached 2-slot shape for `{ value, done }` iterator result objects.
    #[inline]
    pub fn iter_result_shape(&mut self, value_key: Atom, done_key: Atom) -> Option<ShapeId> {
        if let Some(id) = self.iter_result {
            return Some(id);
        }
        let s1 = self.transition(ShapeId::EMPTY, value_key, DEFAULT_FLAGS)?;
        let s2 = self.transition(s1, done_key, DEFAULT_FLAGS)?;
        self.iter_result = Some(s2);
        Some(s2)
    }

    /// Approximate heap bytes backing this shape table (O(1), for `mem_stats`).
    #[inline(always)]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.bytes
    }

    /// Recomputes `heap_bytes` by walking all shapes (test-only invariant verification).
    #[cfg(test)]
    pub(crate) fn recompute_heap_bytes(&self) -> usize {
        let mut bytes = crate::mem_stats::vec_bytes(&self.shapes).saturating_add(
            crate::mem_stats::hash_table_bytes::<((Atom, u8), ShapeId)>(
                self.root_transitions.capacity(),
            ),
        );
        for s in &self.shapes {
            bytes = bytes
                .saturating_add(
                    s.slots
                        .len()
                        .saturating_mul(std::mem::size_of::<(Atom, u8)>()),
                )
                .saturating_add(crate::mem_stats::vec_bytes(&s.transitions));
            if let Some(idx) = &s.index {
                bytes = bytes
                    .saturating_add(std::mem::size_of::<FxHashMap<Atom, u16>>())
                    .saturating_add(crate::mem_stats::hash_table_bytes::<(Atom, u16)>(
                        idx.capacity(),
                    ));
            }
        }
        bytes
    }
}
