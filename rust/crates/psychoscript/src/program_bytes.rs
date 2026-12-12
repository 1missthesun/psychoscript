//! Compiled programs as bytes a host keeps between processes (a disk cache), so a program it ran before starts
//! without parsing or compiling again after a restart.
//!
//! A host that puts a long prelude of its own (a runtime) before every program compiles that prelude once per
//! process: the compiler's prefix cache (`CachedPrefix`). Two kinds of bytes build on it:
//! - a prelude's bytes ([`export_prefix`] / [`import_prefix`]): the cached prefix itself, put back into the cache of
//!   a new process as if it had compiled it;
//! - a program's bytes ([`encode_tail`] / [`decode_tail`]): only what compiling the program added to its prefix (its
//!   own strings, constants, globals, templates, functions and the rest of the top-level code), so they are small,
//!   and decoding one shares the prefix's functions exactly as compiling it would.
//!
//! Like `.psbc` (`module_bytes`), these are host-trusted artifacts: a host writes them from what this build compiled
//! and reads them back into the same build. Even so, a header with this build's bytecode id and a payload checksum
//! turns away bytes of another build, a torn write or a flipped bit, every count and index is checked, and a
//! program's own functions are validated like a module's, so bad bytes are an `Err` (the host compiles instead),
//! never a panic.

use std::sync::Arc;

use num_bigint::{BigInt, Sign};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{CachedPrefix, PREFIX_MIN_BYTES, PrefixBinding, match_cached_prefix, store_cached_prefix};
use crate::bytecode::{
    CLASS_BASE, CLASS_DERIVED, Capture, FuncProto, Ic, Op, PROGRAM_SOURCE_TAG, PosTable, Program, ProtoMeta,
    TemplateSite, assign_ic_slots,
};
use crate::module_bytes::{
    DecodeError, Reader, bytecode_format_id, decode_op, encode_op, fnv64, validate_protos, write_bool, write_len,
    write_str, write_u8, write_var_i32, write_var_u32,
};
use crate::strings::{Atom, NO_ATOM, SavedStr, StrId, Strings};
use crate::value::{Slot, Value};

type D<T> = Result<T, DecodeError>;

const PREFIX_MAGIC: [u8; 4] = *b"PSPX";
const TAIL_MAGIC: [u8; 4] = *b"PSTL";
/// This file's own layout; `bytecode_format_id` covers the instructions, the base strings and the crate version.
/// 2: functions keep their metadata in a shared `ProtoMeta` and their inline-cache slots are dense (given again on
/// decode), and a program's bytes carry its `line_offset`.
/// 3: upstream 0.7's layout: shared `Arc<[Op]>` code with lazily made inline caches, `Slot` constants, run-length
/// source positions (kept here per instruction and packed again on decode), and a function's `length`,
/// `implicit` and module-entry flag in its `ProtoMeta`; strings sit on the shared boot strings (`BaseStrings`).
const VERSION: u32 = 3;
const HEADER_LEN: usize = 24;
const MAX_LOCALS: u32 = 65_535;
const MAX_PREALLOC: usize = 4096;

fn bad(message: impl Into<String>) -> DecodeError {
    DecodeError::new(format!("Invalid program bytes: {}", message.into()))
}

fn begin(magic: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4096);
    out.extend_from_slice(&magic);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&bytecode_format_id().to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out
}

fn seal(mut out: Vec<u8>) -> Vec<u8> {
    let checksum = fnv64(&out[HEADER_LEN..]);
    out[16..HEADER_LEN].copy_from_slice(&checksum.to_le_bytes());
    out
}

fn open(bytes: &[u8], magic: [u8; 4]) -> D<Reader<'_>> {
    let mut r = Reader::new(bytes);
    if r.read_array::<4>()? != magic {
        return Err(bad("not this kind of bytes"));
    }
    if r.read_u32_le()? != VERSION {
        return Err(bad("another layout version"));
    }
    if r.read_u64_le()? != bytecode_format_id() {
        return Err(DecodeError::new("Incompatible program bytes: produced by a different build of psychoscript."));
    }
    let checksum = r.read_u64_le()?;
    if fnv64(&bytes[HEADER_LEN..]) != checksum {
        return Err(bad("payload checksum mismatch"));
    }
    Ok(r)
}

/// The id a host keys its cache of these bytes on: the bytecode format and this file's layout, so bytes written
/// under either an older format or an older layout are turned away (and compiled again), never misread.
pub(crate) fn build_id() -> u64 {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&bytecode_format_id().to_le_bytes());
    bytes[8..12].copy_from_slice(&PREFIX_MAGIC);
    bytes[12..].copy_from_slice(&VERSION.to_le_bytes());
    fnv64(&bytes)
}

fn prefix_hash(entry: &CachedPrefix) -> u64 {
    *entry.hash.get_or_init(|| fnv64(entry.prefix.as_bytes()))
}

fn atom_ok(atoms: &Strings) -> impl Fn(Atom) -> bool + '_ {
    move |a| atoms.atom_str_get(a).is_some_and(|s| s != NO_ATOM)
}

// ---------- pieces ----------

fn write_strings(out: &mut Vec<u8>, atoms: &Strings, bufs_from: usize, atoms_from: usize) {
    let (texts, ids) = atoms.save_from(bufs_from, atoms_from);
    write_len(out, texts.len());
    for s in &texts {
        write_str(out, &s.text);
        write_u8(out, u8::from(s.builder) | (u8::from(s.builtin) << 1));
    }
    write_len(out, ids.len());
    for id in ids {
        write_var_u32(out, id.map_or(0, |i| i + 1));
    }
}

fn read_strings(r: &mut Reader<'_>, atoms: &mut Strings) -> D<()> {
    let n = r.read_count(2)?;
    let mut texts = Vec::with_capacity(n.min(MAX_PREALLOC));
    for _ in 0..n {
        let text = r.read_str()?.to_owned();
        let flags = r.read_u8()?;
        if flags > 3 {
            return Err(bad("string flags"));
        }
        texts.push(SavedStr { text, builder: flags & 1 != 0, builtin: flags & 2 != 0 });
    }
    let m = r.read_count(1)?;
    let mut ids = Vec::with_capacity(m.min(MAX_PREALLOC));
    for _ in 0..m {
        ids.push(r.read_var_u32()?.checked_sub(1));
    }
    if atoms.bufs_len().saturating_add(texts.len()) > crate::vm::DEFAULT_MAX_STRINGS
        || atoms.atoms_len().saturating_add(ids.len()) > crate::vm::DEFAULT_MAX_STRINGS
    {
        return Err(bad("string table exceeds capacity"));
    }
    atoms.restore(texts, ids).map_err(bad)
}

fn write_consts(out: &mut Vec<u8>, consts: &[Slot]) {
    write_len(out, consts.len());
    for &v in consts {
        match v.get() {
            Value::Undef => write_u8(out, 0),
            Value::Null => write_u8(out, 1),
            Value::Bool(false) => write_u8(out, 2),
            Value::Bool(true) => write_u8(out, 3),
            Value::Num(n) => {
                write_u8(out, 4);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Str(id) => {
                write_u8(out, 5);
                write_var_u32(out, id);
            }
            _ => unreachable!("non-literal Value in Program::consts"),
        }
    }
}

fn read_str_id(r: &mut Reader<'_>, bufs: usize) -> D<StrId> {
    let id = r.read_var_u32()?;
    if (id as usize) < bufs { Ok(id) } else { Err(bad(format!("string {id} out of bounds"))) }
}

fn read_consts(r: &mut Reader<'_>, bufs: usize, into: &mut Vec<Slot>) -> D<()> {
    let n = r.read_count(1)?;
    into.reserve(n.min(MAX_PREALLOC));
    for _ in 0..n {
        into.push(Slot::pack(match r.read_u8()? {
            0 => Value::Undef,
            1 => Value::Null,
            2 => Value::Bool(false),
            3 => Value::Bool(true),
            4 => Value::Num(r.read_f64_le()?),
            5 => Value::Str(read_str_id(r, bufs)?),
            t => return Err(bad(format!("const tag {t}"))),
        }));
    }
    Ok(())
}

fn write_bigints(out: &mut Vec<u8>, bigints: &[(u32, BigInt)]) {
    write_len(out, bigints.len());
    for (idx, n) in bigints {
        write_var_u32(out, *idx);
        let (sign, mag) = n.to_bytes_le();
        match sign {
            Sign::NoSign => write_u8(out, 0),
            Sign::Plus | Sign::Minus => {
                write_u8(out, if sign == Sign::Plus { 1 } else { 2 });
                write_len(out, mag.len());
                out.extend_from_slice(&mag);
            }
        }
    }
}

/// Reads BigInt constants into `into`, each at an empty (`Undef`) slot of `consts` past the last one `into` has.
fn read_bigints(r: &mut Reader<'_>, consts: &[Slot], into: &mut Vec<(u32, BigInt)>) -> D<()> {
    let n = r.read_count(2)?;
    for _ in 0..n {
        let idx = r.read_var_u32()?;
        if into.last().is_some_and(|(p, _)| idx <= *p) || consts.get(idx as usize) != Some(&Slot::UNDEF) {
            return Err(bad(format!("BigInt const index {idx}")));
        }
        let value = match r.read_u8()? {
            0 => BigInt::ZERO,
            tag @ (1 | 2) => {
                let len = r.read_count(1)?;
                if len > (crate::builtins::bigint::MAX_BIGINT_BITS as usize / 8) + 1 {
                    return Err(bad("BigInt constant exceeds maximum size"));
                }
                BigInt::from_bytes_le(if tag == 1 { Sign::Plus } else { Sign::Minus }, r.take_bytes(len)?)
            }
            t => return Err(bad(format!("BigInt sign tag {t}"))),
        };
        if !crate::builtins::bigint::fits(&value) {
            return Err(bad("BigInt constant exceeds maximum size"));
        }
        into.push((idx, value));
    }
    Ok(())
}

fn write_atom_list(out: &mut Vec<u8>, list: &[Atom]) {
    write_len(out, list.len());
    for &a in list {
        write_var_u32(out, a);
    }
}

fn read_atom(r: &mut Reader<'_>, ok: &impl Fn(Atom) -> bool) -> D<Atom> {
    let a = r.read_var_u32()?;
    if ok(a) { Ok(a) } else { Err(bad(format!("atom {a} out of bounds"))) }
}

fn read_atom_list(r: &mut Reader<'_>, ok: &impl Fn(Atom) -> bool, into: &mut Vec<Atom>) -> D<()> {
    let n = r.read_count(1)?;
    into.reserve(n.min(MAX_PREALLOC));
    for _ in 0..n {
        into.push(read_atom(r, ok)?);
    }
    Ok(())
}

fn write_templates(out: &mut Vec<u8>, templates: &[TemplateSite]) {
    write_len(out, templates.len());
    for site in templates {
        write_len(out, site.cooked.len());
        for cooked in &site.cooked {
            match cooked {
                None => write_u8(out, 0),
                Some(Value::Str(id)) => {
                    write_u8(out, 1);
                    write_var_u32(out, *id);
                }
                Some(_) => unreachable!("non-string Value in TemplateSite::cooked"),
            }
        }
        write_len(out, site.raw.len());
        for raw in &site.raw {
            match raw {
                Value::Str(id) => write_var_u32(out, *id),
                _ => unreachable!("non-string Value in TemplateSite::raw"),
            }
        }
    }
}

fn read_templates(r: &mut Reader<'_>, bufs: usize, into: &mut Vec<TemplateSite>) -> D<()> {
    let n = r.read_count(2)?;
    for _ in 0..n {
        let cooked_len = r.read_count(1)?;
        let mut cooked = Vec::with_capacity(cooked_len.min(MAX_PREALLOC));
        for _ in 0..cooked_len {
            cooked.push(match r.read_u8()? {
                0 => None,
                1 => Some(Value::Str(read_str_id(r, bufs)?)),
                t => return Err(bad(format!("template tag {t}"))),
            });
        }
        let raw_len = r.read_count(1)?;
        if raw_len != cooked_len {
            return Err(bad("template cooked/raw length mismatch"));
        }
        let mut raw = Vec::with_capacity(raw_len.min(MAX_PREALLOC));
        for _ in 0..raw_len {
            raw.push(Value::Str(read_str_id(r, bufs)?));
        }
        into.push(TemplateSite { cooked, raw });
    }
    Ok(())
}

/// Code and its source offsets, one per instruction (each a delta from the one before).
fn write_code(out: &mut Vec<u8>, code: &[Op], pos: impl ExactSizeIterator<Item = u32>) {
    debug_assert_eq!(code.len(), pos.len());
    write_len(out, code.len());
    for &op in code {
        encode_op(out, op);
    }
    let mut prev: u32 = 0;
    for p in pos {
        write_var_i32(out, p.wrapping_sub(prev) as i32);
        prev = p;
    }
}

fn read_code(r: &mut Reader<'_>, code: &mut Vec<Op>, pos: &mut Vec<u32>) -> D<()> {
    let n = r.read_count(2)?;
    code.reserve(n.min(MAX_PREALLOC));
    pos.reserve(n.min(MAX_PREALLOC));
    for _ in 0..n {
        code.push(decode_op(r)?);
    }
    let mut prev: u32 = 0;
    for _ in 0..n {
        prev = prev.wrapping_add(r.read_var_i32()? as u32);
        pos.push(prev);
    }
    Ok(())
}

fn write_callees(out: &mut Vec<u8>, callees: &[(u32, Box<str>)]) {
    write_len(out, callees.len());
    for (pc, name) in callees {
        write_var_u32(out, *pc);
        write_str(out, name);
    }
}

/// Reads callee names past those `into` has, by ascending instruction index below `code_len`.
fn read_callees(r: &mut Reader<'_>, code_len: usize, into: &mut Vec<(u32, Box<str>)>) -> D<()> {
    let n = r.read_count(2)?;
    for _ in 0..n {
        let pc = r.read_var_u32()?;
        if pc as usize >= code_len || into.last().is_some_and(|(p, _)| pc <= *p) {
            return Err(bad("callee entry out of order or bounds"));
        }
        into.push((pc, Box::from(r.read_str()?)));
    }
    Ok(())
}

fn write_sites(out: &mut Vec<u8>, sites: &[(u32, [u32; 2])]) {
    write_len(out, sites.len());
    for &(pc, [obj, key]) in sites {
        write_var_u32(out, pc);
        write_var_u32(out, obj);
        write_var_u32(out, key);
    }
}

fn read_sites(r: &mut Reader<'_>, code_len: usize, into: &mut Vec<(u32, [u32; 2])>) -> D<()> {
    let n = r.read_count(3)?;
    for _ in 0..n {
        let pc = r.read_var_u32()?;
        let site = [r.read_var_u32()?, r.read_var_u32()?];
        if pc as usize >= code_len || into.last().is_some_and(|(p, _)| pc <= *p) {
            return Err(bad("member site out of order or bounds"));
        }
        into.push((pc, site));
    }
    Ok(())
}

/// A function of the program (never its top level, which goes by parts).
fn write_proto(out: &mut Vec<u8>, p: &FuncProto) {
    debug_assert!(!p.is_program && !p.meta.is_module_entry && p.source_tag == PROGRAM_SOURCE_TAG);
    write_var_u32(out, p.name);
    write_var_u32(out, p.nparams);
    write_var_u32(out, p.meta.length);
    write_var_u32(out, p.nlocals);
    let flags: u8 = u8::from(p.is_async)
        | (u8::from(p.is_generator) << 1)
        | (u8::from(p.is_arrow) << 2)
        | (u8::from(p.home) << 3)
        | (u8::from(p.needs_extra) << 4)
        | (u8::from(p.meta.implicit) << 5);
    write_u8(out, flags);
    write_u8(out, p.class);
    match p.meta.text {
        None => write_u8(out, 0),
        Some([start, end]) => {
            write_u8(out, 1);
            write_var_u32(out, start);
            write_var_u32(out, end);
        }
    }
    write_len(out, p.meta.captures.len());
    for cap in &p.meta.captures {
        match *cap {
            Capture::Cell(i) => {
                write_u8(out, 0);
                write_var_u32(out, i);
            }
            Capture::Upval(i) => {
                write_u8(out, 1);
                write_var_u32(out, i);
            }
        }
    }
    write_code(out, &p.code, p.meta.pos.iter());
    write_callees(out, &p.meta.callees);
    write_sites(out, &p.meta.sites);
}

fn read_proto(r: &mut Reader<'_>, ok: &impl Fn(Atom) -> bool, code_text: &str) -> D<FuncProto> {
    let name = read_atom(r, ok)?;
    let nparams = r.read_var_u32()?;
    let length = r.read_var_u32()?;
    let nlocals = r.read_var_u32()?;
    if nlocals > MAX_LOCALS || nparams > nlocals {
        return Err(bad("function local/param counts"));
    }
    let flags = r.read_u8()?;
    if flags >> 6 != 0 {
        return Err(bad("function flags"));
    }
    let class = r.read_u8()?;
    if class != 0 && class != CLASS_BASE && class != CLASS_DERIVED {
        return Err(bad(format!("class kind {class}")));
    }
    let text = match r.read_u8()? {
        0 => None,
        1 => {
            let (start, end) = (r.read_var_u32()?, r.read_var_u32()?);
            if start > end
                || end as usize > code_text.len()
                || !code_text.is_char_boundary(start as usize)
                || !code_text.is_char_boundary(end as usize)
            {
                return Err(bad("function source span out of bounds"));
            }
            Some([start, end])
        }
        t => return Err(bad(format!("text span tag {t}"))),
    };
    let ncaps = r.read_count(2)?;
    let mut captures = Vec::with_capacity(ncaps.min(MAX_PREALLOC));
    for _ in 0..ncaps {
        captures.push(match r.read_u8()? {
            0 => Capture::Cell(r.read_var_u32()?),
            1 => Capture::Upval(r.read_var_u32()?),
            t => return Err(bad(format!("capture tag {t}"))),
        });
    }
    let (mut code, mut pos) = (Vec::new(), Vec::new());
    read_code(r, &mut code, &mut pos)?;
    if code.is_empty() {
        return Err(bad("function has no bytecode"));
    }
    let mut callees = Vec::new();
    read_callees(r, code.len(), &mut callees)?;
    let mut sites = Vec::new();
    read_sites(r, code.len(), &mut sites)?;
    // The bytes keep no inline-cache slots: they are given again as the compiler gave them.
    let ic_len = assign_ic_slots(&mut code);
    Ok(FuncProto {
        ic: Ic::default(),
        code: Arc::from(code),
        meta: Arc::new(ProtoMeta {
            pos: PosTable::from_dense(pos),
            captures: captures.into_boxed_slice(),
            callees: callees.into_boxed_slice(),
            sites: sites.into_boxed_slice(),
            text,
            ic_len,
            length,
            is_module_entry: false,
            implicit: flags & (1 << 5) != 0,
        }),
        name,
        nparams,
        nlocals,
        source_tag: PROGRAM_SOURCE_TAG,
        is_async: flags & 1 != 0,
        is_generator: flags & (1 << 1) != 0,
        is_arrow: flags & (1 << 2) != 0,
        is_program: false,
        class,
        home: flags & (1 << 3) != 0,
        needs_extra: flags & (1 << 4) != 0,
    })
}

fn write_map<K>(out: &mut Vec<u8>, map: &FxHashMap<K, u32>, mut key: impl FnMut(&mut Vec<u8>, &K)) {
    let mut entries: Vec<(&K, u32)> = map.iter().map(|(k, &v)| (k, v)).collect();
    entries.sort_by_key(|&(_, v)| v);
    write_len(out, entries.len());
    for (k, v) in entries {
        key(out, k);
        write_var_u32(out, v);
    }
}

fn read_map<K: std::hash::Hash + Eq>(
    r: &mut Reader<'_>,
    below: usize,
    mut key: impl FnMut(&mut Reader<'_>) -> D<K>,
) -> D<FxHashMap<K, u32>> {
    let n = r.read_count(2)?;
    let mut map = FxHashMap::with_capacity_and_hasher(n.min(MAX_PREALLOC), Default::default());
    for _ in 0..n {
        let k = key(r)?;
        let v = r.read_var_u32()?;
        if v as usize >= below || map.insert(k, v).is_some() {
            return Err(bad("table entry out of bounds or repeated"));
        }
    }
    Ok(map)
}

// ---------- the prelude (a cached prefix) ----------

/// The bytes of the compiled prefix `code` starts with, if this process has one cached.
pub(crate) fn export_prefix(code: &str) -> Option<Vec<u8>> {
    let e = match_cached_prefix(code)?;
    let mut out = begin(PREFIX_MAGIC);
    write_len(&mut out, e.prefix.len());
    out.extend_from_slice(&prefix_hash(&e).to_le_bytes());
    write_len(&mut out, e.nesting);
    write_str(&mut out, &e.stub);
    write_len(&mut out, e.stub_stmts);
    write_len(&mut out, e.bindings.len());
    for b in &e.bindings {
        write_str(&mut out, &b.name);
        write_var_u32(&mut out, b.slot);
        write_bool(&mut out, b.is_const);
    }
    let mut unbound: Vec<&String> = e.unbound_names.iter().collect();
    unbound.sort();
    write_len(&mut out, unbound.len());
    for name in unbound {
        write_str(&mut out, name);
    }
    let (base_bufs, base_atoms) = super::fresh_atoms_counts();
    write_strings(&mut out, &e.atoms, base_bufs, base_atoms);
    write_bool(&mut out, e.names_constructor);
    write_consts(&mut out, &e.consts);
    write_bigints(&mut out, &e.bigints);
    write_atom_list(&mut out, &e.globals);
    write_templates(&mut out, &e.templates);
    write_map(&mut out, &e.str_consts, |o, k| write_str(o, k));
    write_map(&mut out, &e.num_consts, |o, k| o.extend_from_slice(&k.to_le_bytes()));
    write_map(&mut out, &e.big_consts, |o, k| write_str(o, k));
    write_map(&mut out, &e.global_of, |o, k| write_var_u32(o, *k));
    write_var_u32(&mut out, e.top_nlocals);
    write_code(&mut out, &e.top_code, e.top_pos.iter().copied());
    write_callees(&mut out, &e.top_callees);
    write_sites(&mut out, &e.top_sites);
    write_len(&mut out, e.protos.len());
    for p in &e.protos {
        write_proto(&mut out, p);
    }
    Some(seal(out))
}

/// Puts a prefix [`export_prefix`] wrote back into the compiler's cache, as if this process had compiled it; `code`
/// must start with its text. Returns the prefix's length.
pub(crate) fn import_prefix(bytes: &[u8], code: &str) -> D<usize> {
    let mut r = open(bytes, PREFIX_MAGIC)?;
    let len = r.read_var_u32()? as usize;
    let hash = r.read_u64_le()?;
    if len < PREFIX_MIN_BYTES || len >= code.len() || !code.is_char_boundary(len) {
        return Err(bad("prefix length doesn't fit the program"));
    }
    let text = &code[..len];
    if fnv64(text.as_bytes()) != hash {
        return Err(bad("the program doesn't start with this prefix"));
    }
    if let Some(cached) = match_cached_prefix(code)
        && cached.prefix.len() == len
    {
        return Ok(len);
    }
    let nesting = r.read_var_u32()? as usize;
    let stub = r.read_str()?.to_owned();
    let stub_stmts = r.read_var_u32()? as usize;
    let nbindings = r.read_count(3)?;
    let mut bindings = Vec::with_capacity(nbindings.min(MAX_PREALLOC));
    for _ in 0..nbindings {
        let name = r.read_str()?.to_owned();
        let slot = r.read_var_u32()?;
        let is_const = r.read_bool()?;
        bindings.push(PrefixBinding { name, slot, is_const });
    }
    let nunbound = r.read_count(1)?;
    let mut unbound_names = FxHashSet::default();
    for _ in 0..nunbound {
        unbound_names.insert(r.read_str()?.to_owned());
    }
    let mut atoms = Strings::fresh();
    read_strings(&mut r, &mut atoms)?;
    let bufs = atoms.bufs_len();
    let ok = atom_ok(&atoms);
    let names_constructor = r.read_bool()?;
    let mut consts = Vec::new();
    read_consts(&mut r, bufs, &mut consts)?;
    let mut bigints = Vec::new();
    read_bigints(&mut r, &consts, &mut bigints)?;
    let mut globals = Vec::new();
    read_atom_list(&mut r, &ok, &mut globals)?;
    let mut templates = Vec::new();
    read_templates(&mut r, bufs, &mut templates)?;
    let str_consts = read_map(&mut r, consts.len(), |r| Ok(r.read_str()?.to_owned()))?;
    let num_consts = read_map(&mut r, consts.len(), |r| r.read_u64_le())?;
    let big_consts = read_map(&mut r, consts.len(), |r| Ok(r.read_str()?.to_owned()))?;
    let global_of = read_map(&mut r, globals.len(), |r| read_atom(r, &ok))?;
    let top_nlocals = r.read_var_u32()?;
    if top_nlocals > MAX_LOCALS || bindings.iter().any(|b| b.slot >= top_nlocals) {
        return Err(bad("top-level locals"));
    }
    let (mut top_code, mut top_pos) = (Vec::new(), Vec::new());
    read_code(&mut r, &mut top_code, &mut top_pos)?;
    let mut top_callees = Vec::new();
    read_callees(&mut r, top_code.len(), &mut top_callees)?;
    let mut top_sites = Vec::new();
    read_sites(&mut r, top_code.len(), &mut top_sites)?;
    let nprotos = r.read_count(10)?;
    let mut protos = Vec::with_capacity(nprotos.min(MAX_PREALLOC));
    for _ in 0..nprotos {
        protos.push(Arc::new(read_proto(&mut r, &ok, text)?));
    }
    if r.remaining() != 0 {
        return Err(bad("trailing bytes"));
    }
    // Checked as the program a tail completes: the top level (ended here as a tail ends it) at index 0, then these.
    let mut checked_top = top_code.clone();
    checked_top.extend([Op::Undef, Op::Return]);
    let check = Program {
        protos: std::iter::once(Arc::new(top_proto(&atoms, checked_top, top_pos.clone(), top_nlocals, Vec::new(), Vec::new())))
            .chain(protos.iter().cloned())
            .collect(),
        consts: consts.clone(),
        bigints: Vec::new(),
        globals: globals.clone(),
        templates: templates.clone(),
        names_constructor,
    };
    validate_protos(&check, &ok, len, |_| true)?;
    drop(ok);
    let mut tail_hint = [0u8; 16];
    tail_hint.copy_from_slice(&text.as_bytes()[len - 16..]);
    store_cached_prefix(Arc::new(CachedPrefix {
        prefix: Arc::from(text),
        hash: hash.into(),
        tail_hint,
        nesting,
        stub,
        stub_stmts,
        bindings,
        unbound_names,
        atoms,
        protos,
        top_code,
        top_pos,
        top_nlocals,
        top_callees,
        top_sites,
        consts,
        str_consts,
        num_consts,
        big_consts,
        bigints,
        globals,
        global_of,
        templates,
        names_constructor,
    }));
    Ok(len)
}

/// The program's top-level function as `compile_tail` makes it.
fn top_proto(
    atoms: &Strings,
    mut code: Vec<Op>,
    pos: Vec<u32>,
    nlocals: u32,
    callees: Vec<(u32, Box<str>)>,
    sites: Vec<(u32, [u32; 2])>,
) -> FuncProto {
    let ic_len = assign_ic_slots(&mut code);
    FuncProto {
        ic: Ic::default(),
        code: Arc::from(code),
        meta: Arc::new(ProtoMeta {
            pos: PosTable::from_dense(pos),
            captures: Box::new([]),
            callees: callees.into_boxed_slice(),
            sites: sites.into_boxed_slice(),
            text: None,
            ic_len,
            length: 0,
            is_module_entry: false,
            implicit: false,
        }),
        name: atoms.lookup("").unwrap_or(0),
        nparams: 0,
        nlocals,
        source_tag: PROGRAM_SOURCE_TAG,
        is_async: true,
        is_generator: false,
        is_arrow: false,
        is_program: true,
        class: 0,
        home: false,
        needs_extra: false,
    }
}

// ---------- a program compiled after a prefix ----------

/// What a program compiled after the cached prefix `code` starts with added to it, as bytes; `None` unless it was
/// compiled through that prefix (it shares the prefix's functions).
pub(crate) fn encode_tail(code: &str, program: &Program, atoms: &Strings, line_offset: u32) -> Option<Vec<u8>> {
    let e = match_cached_prefix(code)?;
    let n = e.protos.len();
    let top = program.protos.first()?;
    // Sharing the prefix's functions is what shows the program was compiled through it; a prefix with none can't show
    // that (a whole-program compile looks the same), so its programs aren't kept.
    if n == 0 || program.protos.len() <= n
        || !program.protos[1..=n].iter().zip(e.protos.iter()).all(|(a, b)| Arc::ptr_eq(a, b))
        || !top.is_program
        || top.code.len() < e.top_code.len()
        || top.meta.callees.len() < e.top_callees.len()
        || top.meta.sites.len() < e.top_sites.len()
        || program.consts.len() < e.consts.len()
        || program.bigints.len() < e.bigints.len()
        || program.globals.len() < e.globals.len()
        || program.templates.len() < e.templates.len()
        || atoms.bufs_len() < e.atoms.bufs_len()
        || atoms.atoms_len() < e.atoms.atoms_len()
    {
        return None;
    }
    let tail = &code[e.prefix.len()..];
    let mut out = begin(TAIL_MAGIC);
    write_len(&mut out, e.prefix.len());
    out.extend_from_slice(&prefix_hash(&e).to_le_bytes());
    write_len(&mut out, tail.len());
    out.extend_from_slice(&fnv64(tail.as_bytes()).to_le_bytes());
    write_var_u32(&mut out, line_offset);
    write_strings(&mut out, atoms, e.atoms.bufs_len(), e.atoms.atoms_len());
    write_bool(&mut out, program.names_constructor);
    write_consts(&mut out, &program.consts[e.consts.len()..]);
    write_bigints(&mut out, &program.bigints[e.bigints.len()..]);
    write_atom_list(&mut out, &program.globals[e.globals.len()..]);
    write_templates(&mut out, &program.templates[e.templates.len()..]);
    write_var_u32(&mut out, top.name);
    write_var_u32(&mut out, top.nlocals);
    let at = e.top_code.len();
    if top.meta.pos.expanded_len() != top.code.len() {
        return None;
    }
    write_code(&mut out, &top.code[at..], top.meta.pos.iter().skip(at));
    write_callees(&mut out, &top.meta.callees[e.top_callees.len()..]);
    write_sites(&mut out, &top.meta.sites[e.top_sites.len()..]);
    write_len(&mut out, program.protos.len() - 1 - n);
    for p in &program.protos[1 + n..] {
        write_proto(&mut out, p);
    }
    Some(seal(out))
}

/// The program [`encode_tail`] wrote for `code`, on the prefix this process has cached for it (`Err` without one).
/// Returns the program, its strings and its `line_offset`.
pub(crate) fn decode_tail(code: &str, bytes: &[u8]) -> D<(Program, Strings, u32)> {
    let mut r = open(bytes, TAIL_MAGIC)?;
    let len = r.read_var_u32()? as usize;
    let hash = r.read_u64_le()?;
    let e = match_cached_prefix(code)
        .filter(|e| e.prefix.len() == len && prefix_hash(e) == hash)
        .ok_or_else(|| DecodeError::new("Program bytes need their prelude compiled or imported first."))?;
    let tail_len = r.read_var_u32()? as usize;
    let tail_hash = r.read_u64_le()?;
    let tail = &code[len..];
    if tail.len() != tail_len || fnv64(tail.as_bytes()) != tail_hash {
        return Err(bad("they are another program's"));
    }
    let line_offset = r.read_var_u32()?;
    let mut atoms = e.atoms.clone();
    read_strings(&mut r, &mut atoms)?;
    let bufs = atoms.bufs_len();
    let ok = atom_ok(&atoms);
    let names_constructor = r.read_bool()?;
    let mut consts = e.consts.clone();
    read_consts(&mut r, bufs, &mut consts)?;
    let mut bigints = e.bigints.clone();
    read_bigints(&mut r, &consts, &mut bigints)?;
    let mut globals = e.globals.clone();
    read_atom_list(&mut r, &ok, &mut globals)?;
    let mut templates = e.templates.clone();
    read_templates(&mut r, bufs, &mut templates)?;
    let name = read_atom(&mut r, &ok)?;
    let nlocals = r.read_var_u32()?;
    if nlocals > MAX_LOCALS || nlocals < e.top_nlocals {
        return Err(bad("top-level locals"));
    }
    let (mut top_code, mut top_pos) = (e.top_code.clone(), e.top_pos.clone());
    read_code(&mut r, &mut top_code, &mut top_pos)?;
    let mut callees = e.top_callees.clone();
    read_callees(&mut r, top_code.len(), &mut callees)?;
    let mut sites = e.top_sites.clone();
    read_sites(&mut r, top_code.len(), &mut sites)?;
    let mut top = top_proto(&atoms, top_code, top_pos, nlocals, callees, sites);
    top.name = name;
    let nown = r.read_count(10)?;
    let mut protos = Vec::with_capacity(1 + e.protos.len() + nown.min(MAX_PREALLOC));
    protos.push(Arc::new(top));
    protos.extend(e.protos.iter().cloned());
    for _ in 0..nown {
        protos.push(Arc::new(read_proto(&mut r, &ok, code)?));
    }
    if r.remaining() != 0 {
        return Err(bad("trailing bytes"));
    }
    let program = Program { protos, consts, bigints, globals, templates, names_constructor };
    let first_own = 1 + e.protos.len();
    validate_protos(&program, &ok, code.len(), |i| i == 0 || i >= first_own)?;
    drop(ok);
    Ok((program, atoms, line_offset))
}