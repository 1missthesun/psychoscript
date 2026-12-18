# PsychoScript-in-Blood Architecture & Contract (`namespace ps;`)

All files in `blood/psychoscript/src/` use `namespace ps;`.
There are NO imports in Blood; all non-`priv` declarations in `namespace ps;` are visible across all files in the package.
**CRITICAL RULE:** `priv` is PACKAGE-WIDE in Blood (not file-private!). Every helper function MUST carry its module prefix so two files never collide!

## Hard Blood Rules (MANDATORY for every `.blood` file)
1. **Zero `unsafe`**, **zero `.copy()`** (use `.clone()` for owners, nothing for `copy struct`/`copy enum`), **zero `let mut`** (locals are mutable by default; write `let x: u64 = 0`, NEVER `let mut x = 0`!).
2. **No `pub` keyword** (bare top-level items are public; `priv` hides from external packages).
3. **No `/* */` comments** (only `//` and `///`).
4. **No `as` casts** (use `.to_u8()`, `.to_u16()`, `.to_u32()`, `.to_u64()`, `.to_i32()`, `.to_i64()`, `.to_f64()`).
5. **No `+` on `str`** (use `s.push(t)`, `std.bytes.Bytes`, or `"$a$b"` / `"${expr}"`).
6. **No bare `Some(x)` / `None` / `Ok(x)` / `Err(e)`** as expressions — write `.Some(x)`, `.None`, `.Ok(x)`, `.Err(e)` (or `Option.Some(x)`).
7. **`.len` is a field** on `str`, `[T]`, `[T; N]`; **`.len()` is a method** on `Vec`, `Map`, `Set`, `Bytes`.
8. **`v[i]` is a view** — `v[i].field = x` mutates in place, `v[i].clone()` copies out for affine types, `let x: Slot = v[i]` works directly for `copy` types!
9. **`for x in v` binds a read view** — for `copy` items `x` copies freely; for affine items use `x.clone()` or `for x in move v`.
10. **Integer arithmetic traps on overflow by default!** Put `@overflow(wrap)` on any function doing wrapping/bit-level arithmetic, and ALWAYS mask shift counts (`<< (n & 63)`, `>> (n & 31)`).
11. **`f64.to_i64()` / `f64.to_i32()` saturates (NaN -> 0)** — use `val_to_int32` / `val_to_uint32` for JS bitwise semantics.
12. **`f64.min` / `f64.max` skip NaN** — use `val_math_min` / `val_math_max` for JS `Math.min` / `Math.max`.
13. **No user statics/globals**, **no `Box`**, **no second-class closures stored in locals/fields**, **no `std.os.Libc`** (triggers `AmbientLibc` lint!). Use `std.sys.*` services instead.
14. **Never write `x[1..]`** (open-ended slice refused); always write `x[1..x.len]`.
15. **Every runtime struct MUST be `Portable`** (owned `Vec`/`Map`/`Bytes`/`str`/scalars only — no `[u8]` slices, no `view`, no `linear` handles).

---

## Module Ownership & Exact Shared Contracts

### 1. `value.blood` (prefix: `val_`, `big_`)
64-bit NaN-boxed `Slot` (`copy struct`):
```blood
copy struct Slot { raw: u64 }

const QNAN_BITS: u64      = 0x7ff8_0000_0000_0000u64
const TAG_BASE: u64       = 0xfff7_0000_0000_0000u64
const TAG_SHIFT: u64      = 48u64
const PAYLOAD_MASK32: u64 = 0x0000_0000_ffff_ffffu64
const PAYLOAD_MASK48: u64 = 0x0000_ffff_ffff_ffffu64

const TAG_TOKEN: u64  = 0xfff7u64
const TAG_BIG: u64    = 0xfff8u64
const TAG_UNDEF: u64  = 0xfff9u64
const TAG_NULL: u64   = 0xfffau64
const TAG_BOOL: u64   = 0xfffbu64
const TAG_STR: u64    = 0xfffcu64
const TAG_OBJ: u64    = 0xfffdu64
const TAG_SYM: u64    = 0xfffeu64
const TAG_UNINIT: u64 = 0xffffu64

const SLOT_UNDEF: Slot    = Slot { raw: 0xfff9_0000_0000_0000u64 }
const SLOT_NULL: Slot     = Slot { raw: 0xfffa_0000_0000_0000u64 }
const SLOT_FALSE: Slot    = Slot { raw: 0xfffb_0000_0000_0000u64 }
const SLOT_TRUE: Slot     = Slot { raw: 0xfffb_0000_0000_0001u64 }
const SLOT_UNINIT: Slot   = Slot { raw: 0xffff_0000_0000_0000u64 }
const SLOT_NAN: Slot      = Slot { raw: 0x7ff8_0000_0000_0000u64 }
const SLOT_ZERO: Slot     = Slot { raw: 0x0000_0000_0000_0000u64 }
const SLOT_NEG_ZERO: Slot = Slot { raw: 0x8000_0000_0000_0000u64 }
const SLOT_INF: Slot      = Slot { raw: 0x7ff0_0000_0000_0000u64 }
const SLOT_NEG_INF: Slot  = Slot { raw: 0xfff0_0000_0000_0000u64 }

const SYM_ITERATOR: u32       = 0u32
const SYM_ASYNC_ITERATOR: u32 = 1u32
const SYM_TO_PRIMITIVE: u32   = 2u32
const SYM_TO_STRING_TAG: u32  = 3u32
const SYM_COUNT: u32          = 4u32
```
Required functions in `value.blood`:
- `val_num(x: f64) -> Slot` (canonicalizes NaN to `SLOT_NAN`)
- `val_int(x: i32) -> Slot`
- `val_u32(x: u32) -> Slot`
- `val_bool(b: bool) -> Slot`
- `val_str(id: u32) -> Slot`
- `val_obj(id: u32) -> Slot`
- `val_sym(id: u32) -> Slot`
- `val_big(id: u32) -> Slot`
- `val_token(t: u64) -> Slot`
- `val_tag(s: Slot) -> u64` (returns `s.raw >> 48` if `s.raw >= TAG_BASE`, else `0u64`)
- `val_is_num(s: Slot) -> bool` (`s.raw < TAG_BASE`)
- `val_is_undef(s: Slot) -> bool`
- `val_is_null(s: Slot) -> bool`
- `val_is_nullish(s: Slot) -> bool`
- `val_is_bool(s: Slot) -> bool`
- `val_is_str(s: Slot) -> bool`
- `val_is_obj(s: Slot) -> bool`
- `val_is_sym(s: Slot) -> bool`
- `val_is_big(s: Slot) -> bool`
- `val_is_token(s: Slot) -> bool`
- `val_is_uninit(s: Slot) -> bool`
- `val_as_num(s: Slot) -> f64` (`f64.from_bits(s.raw)`)
- `val_as_bool(s: Slot) -> bool` (`(s.raw & 1u64) != 0u64`)
- `val_as_id(s: Slot) -> u32` (`(s.raw & PAYLOAD_MASK32).to_u32()`)
- `val_as_token(s: Slot) -> u64` (`s.raw & PAYLOAD_MASK48`)
- `val_to_int32(x: f64) -> i32`
- `val_to_uint32(x: f64) -> u32`
- `val_to_integer_or_inf(x: f64) -> f64`
- `val_to_length(x: f64) -> u64`
- `val_is_neg_zero(x: f64) -> bool`
- `val_same_value_num(a: f64, b: f64) -> bool`
- `val_same_value_zero_num(a: f64, b: f64) -> bool`
- `val_f64_to_str(x: f64) -> str` (ECMA-262 Number::toString: `-0 -> "0"`, `NaN -> "NaN"`, `Infinity -> "Infinity"`, `-Infinity -> "-Infinity"`, shortest round-trip!)
- `val_f64_to_radix(x: f64, radix: u32) -> str`
- `val_str_to_f64(s: str) -> f64` (JS ToNumber on string: trims JS whitespace including `\u00A0`/`\uFEFF`, `"" -> 0`, `0x`/`0o`/`0b`, `Infinity`/`+Infinity`/`-Infinity`, else `f64.NAN`)
- `val_fround(x: f64) -> f64`
- `val_f16round(x: f64) -> f64`
- `val_math_min(a: f64, b: f64) -> f64`
- `val_math_max(a: f64, b: f64) -> f64`
- BigInt (`struct BigIntVal { neg: bool, limbs: Vec<u32> }`, little-endian base-2^32 limbs, canonical zero has `neg: false, limbs: []`, max bits `(1 << 20) - 64`):
  - `big_zero() -> BigIntVal`
  - `big_from_i64(n: i64) -> BigIntVal`
  - `big_from_u64(n: u64) -> BigIntVal`
  - `big_from_f64(x: f64) -> Option<BigIntVal>` (fails on non-integer / NaN / Inf)
  - `big_from_str(s: str) -> Option<BigIntVal>` (supports decimal, `0x`, `0o`, `0b`, leading +/-, whitespace)
  - `big_is_zero(b: BigIntVal) -> bool`
  - `big_bit_len(b: BigIntVal) -> u64`
  - `big_eq(a: BigIntVal, b: BigIntVal) -> bool`
  - `big_cmp(a: BigIntVal, b: BigIntVal) -> i32` (`-1`, `0`, `1`)
  - `big_neg(a: BigIntVal) -> BigIntVal`
  - `big_to_f64(a: BigIntVal) -> f64`
  - `big_to_i64_wrap(a: BigIntVal) -> i64`
  - `big_to_u64_wrap(a: BigIntVal) -> u64`
  - `big_to_str(a: BigIntVal, radix: u32) -> str`
  - `big_add(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>` (None if exceeds max bits)
  - `big_sub(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>`
  - `big_mul(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>`
  - `big_div(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>` (None on div-by-zero)
  - `big_rem(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>`
  - `big_pow(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>` (None on negative exp or overflow)
  - `big_bitand(a: BigIntVal, b: BigIntVal) -> BigIntVal`
  - `big_bitor(a: BigIntVal, b: BigIntVal) -> BigIntVal`
  - `big_bitxor(a: BigIntVal, b: BigIntVal) -> BigIntVal`
  - `big_bitnot(a: BigIntVal) -> BigIntVal`
  - `big_shl(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>`
  - `big_shr(a: BigIntVal, b: BigIntVal) -> Option<BigIntVal>`
  - `big_as_int_n(bits: u64, a: BigIntVal) -> BigIntVal`
  - `big_as_uint_n(bits: u64, a: BigIntVal) -> BigIntVal`
  - `big_hash(a: BigIntVal) -> u64`

---

### 2. `strings.blood` (prefix: `str_`)
Hybrid ASCII-fast / UTF-16-exact string table:
```blood
struct StrEntry {
    utf8: str
    utf16: Vec<u16>
    is_ascii: bool
    has_lone_surrogates: bool
    hash: u64
    alive: bool
}

struct StrTable {
    entries: Vec<StrEntry>
    intern: Map<str, u32>
    free_ids: Vec<u32>
    base_count: u32
}
```
Well-known atom constants (`ATOM_EMPTY = 0u32` through `ATOM_BASE_COUNT = 53u32`):
`ATOM_EMPTY=0, ATOM_LENGTH=1, ATOM_PROTOTYPE=2, ATOM_CONSTRUCTOR=3, ATOM_NAME=4, ATOM_MESSAGE=5, ATOM_STACK=6, ATOM_VALUE=7, ATOM_DONE=8, ATOM_NEXT=9, ATOM_RETURN=10, ATOM_THROW=11, ATOM_THEN=12, ATOM_CATCH=13, ATOM_FINALLY=14, ATOM_TO_JSON=15, ATOM_TO_STRING=16, ATOM_VALUE_OF=17, ATOM_PROTO=18, ATOM_DEFAULT=19, ATOM_GET=20, ATOM_SET=21, ATOM_WRITABLE=22, ATOM_ENUMERABLE=23, ATOM_CONFIGURABLE=24, ATOM_CAUSE=25, ATOM_ERRORS=26, ATOM_CODE=27, ATOM_LAST_INDEX=28, ATOM_INDEX=29, ATOM_INPUT=30, ATOM_GROUPS=31, ATOM_INDICES=32, ATOM_BUFFER=33, ATOM_BYTE_LENGTH=34, ATOM_BYTE_OFFSET=35, ATOM_BYTES_PER_ELEMENT=36, ATOM_SIZE=37, ATOM_RAW=38, ATOM_DESCRIPTION=39, ATOM_ARGUMENTS=40, ATOM_CALLER=41, ATOM_CALLEE=42, ATOM_SOURCE=43, ATOM_FLAGS=44, ATOM_GLOBAL=45, ATOM_IGNORE_CASE=46, ATOM_MULTILINE=47, ATOM_DOT_ALL=48, ATOM_UNICODE=49, ATOM_STICKY=50, ATOM_HAS_INDICES=51, ATOM_UNICODE_SETS=52, ATOM_BASE_COUNT=53`.

Required functions in `strings.blood`:
- `str_table_new() -> StrTable` (pre-interns all 53 base atoms in exact order 0..52)
- `str_intern(mut tbl: StrTable, s: str) -> u32`
- `str_intern_bytes(mut tbl: StrTable, b: [u8]) -> u32`
- `str_alloc(mut tbl: StrTable, s: str) -> u32`
- `str_alloc_utf16(mut tbl: StrTable, move units: Vec<u16>) -> u32`
- `str_get_utf8(tbl: StrTable, id: u32) -> str` (lossy U+FFFD if lone surrogates)
- `str_len_utf16(tbl: StrTable, id: u32) -> u64`
- `str_code_unit_at(tbl: StrTable, id: u32, idx: u64) -> Option<u16>`
- `str_code_point_at(tbl: StrTable, id: u32, idx: u64) -> Option<u32>`
- `str_slice_utf16(mut tbl: StrTable, id: u32, start: u64, end: u64) -> u32`
- `str_concat(mut tbl: StrTable, a: u32, b: u32) -> u32`
- `str_eq(tbl: StrTable, a: u32, b: u32) -> bool`
- `str_cmp(tbl: StrTable, a: u32, b: u32) -> i32` (`-1`, `0`, `1` in UTF-16 code-unit order!)
- `str_hash(tbl: StrTable, id: u32) -> u64`
- `str_to_utf16(tbl: StrTable, id: u32) -> Vec<u16>`
- `str_is_well_formed(tbl: StrTable, id: u32) -> bool`
- `str_to_well_formed(mut tbl: StrTable, id: u32) -> u32`
- `str_parse_array_index(tbl: StrTable, id: u32) -> Option<u32>` (canonical uint32 `< 0xFFFF_FFFF`)
- `str_utf8_to_utf16(s: str) -> Vec<u16>`
- `str_utf16_to_utf8_lossy(units: Vec<u16>) -> str`
- `str_from_u32(mut tbl: StrTable, n: u32) -> u32`
- `str_from_i64(mut tbl: StrTable, n: i64) -> u32`

---

### 3. `heap.blood` (prefix: `heap_`, `obj_`, `omap_`)
Object kinds (`u8`):
`KIND_ORDINARY=0, KIND_ARRAY=1, KIND_ARGUMENTS=2, KIND_CLOSURE=3, KIND_NATIVE=4, KIND_BOUND=5, KIND_MAP=6, KIND_SET=7, KIND_WEAKMAP=8, KIND_WEAKSET=9, KIND_PROMISE=10, KIND_GENERATOR=11, KIND_ASYNC_GENERATOR=12, KIND_STORAGE=13, KIND_TYPED_VIEW=14, KIND_REGEXP=15, KIND_DATE=16, KIND_ERROR=17, KIND_ITER=18, KIND_URL=19, KIND_SEARCH_PARAMS=20, KIND_HEADERS=21, KIND_NAMESPACE=22, KIND_TEXT_DECODER=23, KIND_BOXED_PRIM=24`

TypedArray / Buffer / DataView `elem_kind` (`u8`):
`ELEM_U8=0, ELEM_U16=1, ELEM_U32=2, ELEM_I32=3, ELEM_F32=4, ELEM_F64=5, ELEM_ARRAY_BUFFER=6, ELEM_DATA_VIEW=7, ELEM_I8=8, ELEM_U8C=9, ELEM_I16=10, ELEM_F16=11, ELEM_BIG_I64=12, ELEM_BIG_U64=13`

Object flags (`u8`):
`OBJ_NON_EXTENSIBLE=1, OBJ_FROZEN=2, OBJ_SEALED=4, OBJ_SPARSE=8, OBJ_NOT_CALLBACK=16, OBJ_IS_BUFFER=32, OBJ_CONTAINED=64, OBJ_BUILTIN=128`

Property flags (`u8`):
`PROP_ENUM=1, PROP_WRIT=2, PROP_FIXED=4, PROP_ACCESSOR=8, PROP_PENDING_STACK=16, PROP_DEFAULT=3, PROP_HIDDEN=2`

Core structs:
```blood
copy struct Prop {
    key: u32
    is_sym: bool
    flags: u8
    val: Slot           // for PROP_ACCESSOR: val_u32(accessor_id)
}

copy struct PropKey {
    key: u32
    is_sym: bool
}

struct Obj {
    proto: i32          // -1 = null
    flags: u8
    kind: u8
    payload: u32        // index into kind-specific arena
    alive: bool
    visit: u32          // cycle-detection stamp
    props: Vec<Prop>
    prop_idx: Map<u64, u32>   // built lazily when props.len() > 12; key = (is_sym<<32)|key
}

struct ClosureObj {
    proto_id: u32
    upvals: Vec<u32>
    bound_this: Slot    // SLOT_UNINIT if not arrow
    home_obj: i32       // -1 if none
    fields_proto: i32   // -1 if none
    class_parent: i32   // -1 if none
}

struct NativeObj {
    native_id: u32
    data: i64
    name: u32
    length: u8
    is_ctor: bool
    is_host: bool
    host_fn_idx: u32
}

struct BoundObj {
    target: Slot
    this_arg: Slot
    args: Vec<Slot>
}

copy struct AccessorObj {
    get: Slot
    set: Slot
}

copy struct MapEntry {
    key: Slot
    val: Slot
    key_hash: u64
    alive: bool
}

struct OrderedMapObj {
    entries: Vec<MapEntry>
    live_count: u64
    // hash buckets: hash -> Vec<u32> or open-addressed index table
    buckets: Vec<i32>
    next_link: Vec<i32>
}

const PROM_PENDING: u8   = 0u8
const PROM_FULFILLED: u8 = 1u8
const PROM_REJECTED: u8  = 2u8

const REACT_THEN: u8       = 0u8
const REACT_AWAIT: u8      = 1u8
const REACT_COMB_ALL: u8   = 2u8
const REACT_COMB_RACE: u8  = 3u8
const REACT_COMB_SETTLED: u8 = 4u8
const REACT_COMB_ANY: u8   = 5u8
const REACT_FINALLY: u8    = 6u8
const REACT_RESOLVE: u8    = 7u8

struct Reaction {
    kind: u8
    on_fulfill: Slot
    on_reject: Slot
    child_promise: i32
    aux_id: u32          // coroutine_id or combinator_id
    aux_idx: u32         // index in combinator
}

struct PromiseObj {
    state: u8
    result: Slot
    reactions: Vec<Reaction>
    handled: bool
    throw_offset: u32
}

struct CombinatorObj {
    kind: u8             // 0=all, 1=allSettled, 2=any
    promise_id: u32
    results: Vec<Slot>
    remaining: u32
    done: bool
}

const GEN_SUSPENDED_START: u8 = 0u8
const GEN_SUSPENDED_YIELD: u8 = 1u8
const GEN_EXECUTING: u8       = 2u8
const GEN_COMPLETED: u8       = 3u8

struct SavedFrame {
    proto_id: u32
    pc: u32
    locals: Vec<Slot>
    upvals: Vec<u32>
    stack: Vec<Slot>
    handlers: Vec<Handler>
    this_val: Slot
    callee_val: Slot
    args_obj: i32
    yield_pc: u32
    is_ctor: bool
    ctor_obj: Slot
}

struct AsyncGenReq {
    req_kind: u8         // 0=next, 1=return, 2=throw
    arg: Slot
    promise_id: u32
}

struct GenObj {
    state: u8
    is_async: bool
    saved: SavedFrame
    queue: Vec<AsyncGenReq>
    delegate_iter: Slot
}

struct BytesStorage {
    data: Vec<u8>
    detached: bool
    buffer_obj: i32
}

copy struct TypedViewObj {
    store_id: u32
    byte_offset: u64
    byte_len: u64
    elem_len: u64
    elem_kind: u8
    buffer_obj: i32
}

struct RegExpObj {
    pattern: u32         // StrId
    flags: u8            // bit0=g, 1=i, 2=m, 3=s, 4=u, 5=y, 6=d, 7=v
    last_index: Slot
}

struct ErrorObj {
    kind_name: u32       // StrId ("Error", "TypeError", etc.)
    message: u32         // StrId
    stack_str: u32       // StrId
    host_kind: str       // non-empty if host Failure
    offset: u32
    has_offset: bool
}

const ITER_ARRAY: u8   = 0u8
const ITER_STRING: u8  = 1u8
const ITER_MAP: u8     = 2u8
const ITER_SET: u8     = 3u8
const ITER_TYPED: u8   = 4u8
const ITER_HELPER: u8  = 5u8
const ITER_ASYNC_FROM_SYNC: u8 = 6u8
const ITER_KEYS: u8    = 7u8

struct IterObj {
    kind: u8
    target: Slot
    index: u64
    sub_kind: u8         // 0=values, 1=keys, 2=entries (or helper op: 0=map,1=filter,2=take,3=drop,4=flatMap)
    done: bool
    callback: Slot
    limit: u64
    extra_keys: Vec<u32>
    inner_iter: Slot
}

struct KeyValPair {
    key: str
    val: str
}

struct UrlObj {
    href: str
    protocol: str
    username: str
    password: str
    hostname: str
    port: str
    pathname: str
    search: str
    hash: str
    params_obj: i32
}

struct SearchParamsObj {
    entries: Vec<KeyValPair>
    url_obj: i32
}

struct HeadersObj {
    entries: Vec<KeyValPair>
}

struct NamespaceObj {
    ns_idx: u32
    path: Vec<str>
}

struct TextDecoderObj {
    encoding: str
    fatal: bool
    ignore_bom: bool
    bom_seen: bool
    pending: Vec<u8>
}

struct Heap {
    objs: Vec<Obj>
    free_objs: Vec<u32>
    arrays: Vec<Vec<Slot>>
    closures: Vec<ClosureObj>
    natives: Vec<NativeObj>
    bounds: Vec<BoundObj>
    accessors: Vec<AccessorObj>
    maps: Vec<OrderedMapObj>
    promises: Vec<PromiseObj>
    combinators: Vec<CombinatorObj>
    generators: Vec<GenObj>
    storages: Vec<BytesStorage>
    typed_views: Vec<TypedViewObj>
    bigints: Vec<BigIntVal>
    regexps: Vec<RegExpObj>
    dates: Vec<f64>
    errors: Vec<ErrorObj>
    iters: Vec<IterObj>
    urls: Vec<UrlObj>
    search_params: Vec<SearchParamsObj>
    headers: Vec<HeadersObj>
    namespaces: Vec<NamespaceObj>
    text_decoders: Vec<TextDecoderObj>
    boxed_prims: Vec<Slot>
    visit_stamp: u32
    builtin_watermark: u32
}
```
Notice `SavedFrame` uses `Handler` (defined in `bytecode.blood`) and `BigIntVal` (defined in `value.blood`), so `heap.blood` cleanly references both!

---

### 4. `diagnostic.blood` (prefix: `diag_`)
```blood
const DIAG_PARSE_ERROR: u8          = 0u8
const DIAG_UNSUPPORTED_SYNTAX: u8   = 1u8
const DIAG_INVALID_DATA_VALUE: u8   = 2u8
const DIAG_TIMEOUT_EXCEEDED: u8     = 3u8
const DIAG_SLICE_EXCEEDED: u8       = 4u8
const DIAG_MEMORY_LIMIT_EXCEEDED: u8 = 5u8
const DIAG_STEP_EXCEEDED: u8        = 6u8
const DIAG_EXECUTION_FAILURE: u8    = 7u8
const DIAG_TRUNCATED: u8            = 8u8
const DIAG_HOST: u8                 = 9u8

struct Diagnostic {
    kind: u8
    host_kind: str
    message: str
    has_loc: bool
    line: u32
    col: u32
    suggestions: Vec<str>
}

struct Limits {
    has_timeout_ms: bool
    timeout_ms: u64
    has_max_output_bytes: bool
    max_output_bytes: u64
    has_max_heap_bytes: bool
    max_heap_bytes: u64
    max_value_depth: u32         // default 256, max 256
    max_source_bytes: u64        // default 262144 (256 KiB)
    has_slice_ms: bool
    slice_ms: u64
    has_max_steps: bool
    max_steps: u64
}

copy struct TranslateCfg {
    functions_mode: u32          // 0=Error, 1=Drop, 2=Mark, 3=Source
    promises_mode: u32           // 0=Error, 1=Await
}

struct ConsoleState {
    counts: Map<str, u64>
    timers: Map<str, i64>
    indent: u32
}

struct OutcomeData {
    ok: bool
    value_json: str
    error: Diagnostic
    warnings: Vec<Diagnostic>
    logs: Vec<str>
    truncated: bool
    metadata_json: str
}
```

---

### 5. `bytecode.blood` (prefix: `bc_`)
```blood
copy struct Inst { op: u8, a: u32, b: u32 }
copy struct Capture { is_local: bool, idx: u32 }
copy struct Handler { pc: u32, sp: u32, is_finally: bool, frame_idx: u32 }

struct TemplateSite {
    cooked: Vec<i32>       // StrId, or -1 for invalid escape -> undefined
    raw: Vec<u32>          // StrId
}

struct FuncProto {
    name: u32
    code: Vec<Inst>
    pos: Vec<u32>
    nparams: u32
    nlocals: u32
    rest_slot: i32
    has_arguments: bool
    is_async: bool
    is_generator: bool
    is_arrow: bool
    is_program: bool
    class_kind: u8         // 0=none, 1=base, 2=derived
    captures: Vec<Capture>
    length: u32
    source_start: u32
    source_end: u32
}

struct ProgramData {
    protos: Vec<FuncProto>
    consts: Vec<Slot>
    const_strs: Vec<u32>
    const_bigints: Vec<BigIntVal>
    globals: Vec<u32>
    templates: Vec<TemplateSite>
    source: str
    module_name: str
    regex_pats: Vec<u32>
    regex_flags: Vec<u8>
}
```
Exact opcode constants (`OP_*`: `u8`, 0..125):
- Stack/Const: `OP_NOP=0, OP_POP=1, OP_DUP=2, OP_DUP2=3, OP_SWAP=4, OP_ROT3=5, OP_UNDEF=6, OP_NULL=7, OP_TRUE=8, OP_FALSE=9, OP_UNINIT=10, OP_INT=11, OP_CONST=12, OP_STR=13, OP_BIGINT=14, OP_REGEXP=15, OP_TEMPLATE=16`
- Vars/Cells/Upvals: `OP_GET_LOCAL=17, OP_SET_LOCAL=18, OP_GET_LOCAL_CHK=19, OP_NEW_CELL=20, OP_GET_CELL=21, OP_SET_CELL=22, OP_GET_CELL_CHK=23, OP_GET_UPVAL=24, OP_SET_UPVAL=25, OP_GET_UPVAL_CHK=26, OP_GET_GLOBAL=27, OP_TYPEOF_GLOBAL=28, OP_THIS=29, OP_CALLEE=30, OP_ARGUMENTS=31, OP_REST=32`
- Props/Elems: `OP_GET_PROP=33, OP_SET_PROP=34, OP_DEL_PROP=35, OP_GET_ELEM=36, OP_SET_ELEM=37, OP_DEL_ELEM=38, OP_IN=39, OP_INSTANCEOF=40, OP_TO_KEY=41, OP_REQUIRE_COERCIBLE=42, OP_GET_METHOD=43`
- Literals/Classes: `OP_NEW_OBJECT=44, OP_NEW_ARRAY=45, OP_ARRAY_PUSH=46, OP_ARRAY_SPREAD=47, OP_OBJECT_SPREAD=48, OP_OBJ_REST=49, OP_DEFINE_FIELD=50, OP_DEFINE_ELEM=51, OP_DEFINE_ACCESSOR=52, OP_DEFINE_ACCESSOR_ELEM=53, OP_CLOSURE=54, OP_CLASS=55, OP_DEFINE_METHOD=56, OP_DEFINE_METHOD_ELEM=57, OP_SET_FIELDS=58, OP_INIT_FIELDS=59, OP_INIT_STATIC=60, OP_SUPER_CALL=61, OP_SUPER_BIND=62, OP_GET_SUPER=63, OP_SET_SUPER=64, OP_CTOR_RETURN=65, OP_DEFINE_CLASS_FIELD=66`
- Arithmetic/Unary/Compare: `OP_ADD=67, OP_SUB=68, OP_MUL=69, OP_DIV=70, OP_MOD=71, OP_POW=72, OP_BIT_AND=73, OP_BIT_OR=74, OP_BIT_XOR=75, OP_SHL=76, OP_SHR=77, OP_USHR=78, OP_EQ=79, OP_NE=80, OP_STRICT_EQ=81, OP_STRICT_NE=82, OP_LT=83, OP_LE=84, OP_GT=85, OP_GE=86, OP_NEG=87, OP_POS=88, OP_NOT=89, OP_BIT_NOT=90, OP_TYPEOF=91, OP_INC=92, OP_DEC=93, OP_TO_NUMERIC=94, OP_CONCAT=95`
- Fused hot ops (for benchmarks!): `OP_INC_LOCAL=96, OP_DEC_LOCAL=97, OP_ADD_LOCAL_I=98, OP_SUB_LOCAL_I=99, OP_FOR_LOOP_LT=100, OP_FOR_LOOP_LE=101, OP_ADD_I=102, OP_MUL_I=103, OP_MOD_I=104`
- Control/Calls: `OP_JUMP=105, OP_JUMP_IF_FALSE=106, OP_JUMP_IF_TRUE=107, OP_JUMP_IF_FALSE_KEEP=108, OP_JUMP_IF_TRUE_KEEP=109, OP_JUMP_IF_NOT_NULLISH_KEEP=110, OP_JUMP_IF_NOT_UNDEF=111, OP_CALL=112, OP_CALL_SPREAD=113, OP_NEW=114, OP_NEW_SPREAD=115, OP_RETURN=116`
- Async/Gen/Iter/Try/Throw: `OP_GEN_START=117, OP_AWAIT=118, OP_YIELD=119, OP_YIELD_STAR=120, OP_GET_ITER=121, OP_GET_ASYNC_ITER=122, OP_ITER_NEXT=123, OP_ITER_STEP=124, OP_ITER_REST=125, OP_ITER_CLOSE=126, OP_FOR_IN=127, OP_PUSH_CATCH=128, OP_PUSH_FINALLY=129, OP_POP_TRY=130, OP_THROW=131, OP_THROW_CONST=132, OP_THROW_REF=133, OP_THROW_TYPE=134, OP_THROW_UNSUPPORTED=135, OP_IMPORT=136`

---

### 6. `gc.blood` (prefix: `gc_`)
- `struct GcState`, `struct HeapMeter`
- `gc_new() -> GcState`, `gc_collect(mut gc: GcState, mut heap: Heap, mut strs: StrTable, cells: Vec<Slot>, roots: Vec<Slot>) -> u64`
- `gc_measure_bytes(heap: Heap, strs: StrTable, cells: Vec<Slot>, roots: Vec<Slot>, log_bytes: u64) -> u64`
- `gc_meter_new(lim: Limits) -> HeapMeter`, `gc_meter_charge(mut m: HeapMeter, bytes: u64) -> bool`, `gc_meter_needs_measure(m: HeapMeter, heap_len: u64, str_len: u64) -> bool`

---

### 7. `lexer.blood` (prefix: `lex_`)
Token kinds `TOK_*` (`u8`):
`TOK_EOF=0, TOK_IDENT=1, TOK_NUM=2, TOK_BIGINT=3, TOK_STR=4, TOK_NO_SUB_TMPL=5, TOK_TMPL_HEAD=6, TOK_TMPL_MID=7, TOK_TMPL_TAIL=8, TOK_REGEX=9, TOK_LPAREN=10, TOK_RPAREN=11, TOK_LBRACE=12, TOK_RBRACE=13, TOK_LBRACKET=14, TOK_RBRACKET=15, TOK_SEMI=16, TOK_COMMA=17, TOK_DOT=18, TOK_ELLIPSIS=19, TOK_COLON=20, TOK_QUESTION=21, TOK_QDOT=22, TOK_QQ=23, TOK_ARROW=24, TOK_PLUS=25, TOK_MINUS=26, TOK_STAR=27, TOK_SLASH=28, TOK_PERCENT=29, TOK_STARSTAR=30, TOK_PLUSPLUS=31, TOK_MINUSMINUS=32, TOK_AMP=33, TOK_PIPE=34, TOK_CARET=35, TOK_TILDE=36, TOK_BANG=37, TOK_AMPAMP=38, TOK_PIPEPIPE=39, TOK_LT=40, TOK_LE=41, TOK_GT=42, TOK_GE=43, TOK_SHL=44, TOK_SHR=45, TOK_USHR=46, TOK_EQ=47, TOK_EQEQ=48, TOK_EQEQEQ=49, TOK_BANGEQ=50, TOK_BANGEQEQ=51, TOK_PLUSEQ=52, TOK_MINUSEQ=53, TOK_STAREQ=54, TOK_SLASHEQ=55, TOK_PERCENTEQ=56, TOK_STARSTAREQ=57, TOK_SHLEQ=58, TOK_SHREQ=59, TOK_USHREQ=60, TOK_AMPEQ=61, TOK_PIPEEQ=62, TOK_CARETEQ=63, TOK_AMPAMPEQ=64, TOK_PIPEPIPEEQ=65, TOK_QQEQ=66, TOK_KW_BREAK=67, TOK_KW_CASE=68, TOK_KW_CATCH=69, TOK_KW_CLASS=70, TOK_KW_CONST=71, TOK_KW_CONTINUE=72, TOK_KW_DEBUGGER=73, TOK_KW_DEFAULT=74, TOK_KW_DELETE=75, TOK_KW_DO=76, TOK_KW_ELSE=77, TOK_KW_EXPORT=78, TOK_KW_EXTENDS=79, TOK_KW_FALSE=80, TOK_KW_FINALLY=81, TOK_KW_FOR=82, TOK_KW_FUNCTION=83, TOK_KW_IF=84, TOK_KW_IMPORT=85, TOK_KW_IN=86, TOK_KW_INSTANCEOF=87, TOK_KW_NEW=88, TOK_KW_NULL=89, TOK_KW_RETURN=90, TOK_KW_SUPER=91, TOK_KW_SWITCH=92, TOK_KW_THIS=93, TOK_KW_THROW=94, TOK_KW_TRUE=95, TOK_KW_TRY=96, TOK_KW_TYPEOF=97, TOK_KW_VAR=98, TOK_KW_VOID=99, TOK_KW_WHILE=100, TOK_KW_WITH=101, TOK_KW_YIELD=102, TOK_KW_AWAIT=103, TOK_KW_LET=104, TOK_ERROR=105`

```blood
struct Token {
    kind: u8
    start: u32
    end: u32
    had_newline: bool
    num_val: f64
    str_val: str         // ident text, decoded string/cooked template, bigint digits, regex pattern
    raw_val: str         // raw template text or regex flags
    utf16_val: Vec<u16>  // non-empty if string/template contains lone surrogates or non-ASCII
    has_utf16: bool
    cooked_invalid: bool // invalid escape in tagged template
}

struct Lexer {
    src: str
    pos: u64
    len: u64
    cur: Token
    has_peek: bool
    peek_tok: Token
    error: str
    error_pos: u32
}
```
Required functions:
- `lex_new(src: str) -> Lexer` (advances to first token in `lex.cur`)
- `lex_next(mut lex: Lexer) -> Token` (returns current token, advances `lex.cur`)
- `lex_peek(mut lex: Lexer) -> Token` (peeks next token after `lex.cur`)
- `lex_scan_regex(mut lex: Lexer) -> Token` (re-scans starting at `lex.cur.start` when `lex.cur.kind` is `TOK_SLASH` or `TOK_SLASHEQ` as a RegExp literal `/pattern/flags`, advancing `lex.cur` past it!)
- `lex_continue_template(mut lex: Lexer) -> Token` (re-scans starting at `lex.cur.start` when `lex.cur.kind == TOK_RBRACE` to produce `TOK_TMPL_MID` or `TOK_TMPL_TAIL`!)
- `lex_tok_is_ident_like(kind: u8) -> bool` (identifier or keyword usable as property name)

---

### 8 & 9. `parser_expr.blood` (`pe_`, `ast_`) & `parser_stmt.blood` (`ps_`)
Flat AST Arena (defined in `parser_expr.blood`, shared with `parser_stmt.blood` & `compiler.blood`):
- `AST_NONE: u32 = 0xffff_ffffu32`
- `EXPR_*` (`u8`): `NUM=0, BIGINT=1, STR=2, BOOL=3, NULL=4, THIS=5, IDENT=6, ARRAY=7, OBJECT=8, FUNC=9, ARROW=10, CLASS=11, TEMPLATE=12, TAGGED_TEMPLATE=13, REGEXP=14, MEMBER=15, OPT_MEMBER=16, CALL=17, OPT_CALL=18, NEW=19, UNARY=20, UPDATE=21, BINARY=22, LOGICAL=23, COND=24, ASSIGN=25, SEQ=26, AWAIT=27, YIELD=28, SPREAD=29, SUPER=30, IMPORT_CALL=31, UNSUPPORTED=32`
- `STMT_*` (`u8`): `BLOCK=0, EMPTY=1, EXPR=2, VAR=3, FUNC=4, CLASS=5, IF=6, WHILE=7, DO_WHILE=8, FOR=9, FOR_IN=10, FOR_OF=11, SWITCH=12, TRY=13, THROW=14, RETURN=15, BREAK=16, CONTINUE=17, LABELED=18, IMPORT=19, UNSUPPORTED=20`
- `PAT_*` (`u8`): `IDENT=0, ARRAY=1, OBJECT=2, ASSIGN=3, REST=4, EXPR=5` (for assignment targets like `a.b = 1` or `a[i] = 1`)
- `VAR_VAR=0u8, VAR_LET=1u8, VAR_CONST=2u8`
- Cross-file parser functions:
  - In `parser_expr.blood`: `ast_arena_new() -> AstArena`, `pe_parse_expr(mut p: Parser) -> u32`, `pe_parse_assign(mut p: Parser) -> u32`, `pe_parse_pat(mut p: Parser) -> u32`, `pe_parse_func_params(mut p: Parser) -> (u32, u32)`, `pe_error(mut p: Parser, msg: str, pos: u32)`.
  - In `parser_stmt.blood`: `ps_parse_block_stmts(mut p: Parser) -> (u32, u32)`, `ps_parse_class_members(mut p: Parser) -> (u32, u32)`, `ps_parse_stmt(mut p: Parser) -> u32`, `ps_parse_program(src: str, max_source_bytes: u64) -> ParseResult`.
  - `struct ParseResult { ok: bool, arena: AstArena, body_start: u32, body_len: u32, error: Diagnostic }`

---

### 10. `compiler.blood` (`comp_`)
- `struct CompileResult { ok: bool, program: ProgramData, error: Diagnostic }`
- `comp_compile(src: str, module_name: str, max_source_bytes: u64, mut strs: StrTable) -> CompileResult`
- `comp_compile_ast(arena: AstArena, body_start: u32, body_len: u32, src: str, module_name: str, mut strs: StrTable) -> CompileResult`

---

### Wave 3 & 4 Contracts (Preview for Alignment)
- **`vm.blood` (`Vm`, `Frame`, `vm_run`, `vm_call`, `vm_throw`)**: holds `heap: Heap`, `strs: StrTable`, `gc: GcState`, `meter: HeapMeter`, `limits: Limits`, `translate: TranslateCfg`, `console: ConsoleState`, `program: ProgramData`, `stack: Vec<Slot>`, `frames: Vec<Frame>`, `handlers: Vec<Handler>`, `cells: Vec<Slot>`, `globals: Map<u32, Slot>`, `jobs: Vec<Job>`, `coroutines: Vec<Coroutine>`, `logs: Vec<str>`, `warnings: Vec<Diagnostic>`, `host_fns: Vec<HostFnEntry>`, `host_nss: Vec<HostNsEntry>`, `pending_calls: Vec<PendingHostCall>`, `fatal: Option<Diagnostic>`, `steps: u64`, `start_ns: u64`, `slice_start_ns: u64`, `rng_state: u64`, `protos: BuiltinProtos`.
- **`abi.blood` (`@export("ps_*")`)**: `ps_abi_version`, `ps_runtime_new`, `ps_runtime_free`, `ps_runtime_set_limits`, `ps_runtime_set_translate`, `ps_runtime_register_host_fn`, `ps_runtime_register_namespace`, `ps_runtime_set_bindings_json`, `ps_runtime_eval`, `ps_runtime_last_outcome`, `ps_runtime_compile`, `ps_runtime_eval_compiled`, `ps_runtime_eval_resumable`, `ps_runtime_pending_call`, `ps_runtime_resume_call`, `ps_runtime_snapshot_to_bytes`, `ps_runtime_snapshot_from_bytes`, `ps_session_start`, `ps_session_call`, `ps_session_eval_module`, `ps_runtime_heap_bytes`, `ps_runtime_gc_collect`.
---

## Exact AST Structs (defined in `parser_expr.blood`, used by `parser_stmt.blood` & `compiler.blood`)

```blood
const AST_NONE: u32 = 0xffff_ffffu32
const MAX_PARSE_DEPTH: u32 = 2000u32

// Expr kinds
const EXPR_NUM: u8             = 0u8
const EXPR_BIGINT: u8          = 1u8
const EXPR_STR: u8             = 2u8
const EXPR_BOOL: u8            = 3u8
const EXPR_NULL: u8            = 4u8
const EXPR_THIS: u8            = 5u8
const EXPR_IDENT: u8           = 6u8
const EXPR_ARRAY: u8           = 7u8
const EXPR_OBJECT: u8          = 8u8
const EXPR_FUNC: u8            = 9u8
const EXPR_ARROW: u8           = 10u8
const EXPR_CLASS: u8           = 11u8
const EXPR_TEMPLATE: u8        = 12u8
const EXPR_TAGGED_TEMPLATE: u8 = 13u8
const EXPR_REGEXP: u8          = 14u8
const EXPR_MEMBER: u8          = 15u8
const EXPR_OPT_MEMBER: u8      = 16u8
const EXPR_CALL: u8            = 17u8
const EXPR_OPT_CALL: u8        = 18u8
const EXPR_NEW: u8             = 19u8
const EXPR_UNARY: u8           = 20u8
const EXPR_UPDATE: u8          = 21u8
const EXPR_BINARY: u8          = 22u8
const EXPR_LOGICAL: u8         = 23u8
const EXPR_COND: u8            = 24u8
const EXPR_ASSIGN: u8          = 25u8
const EXPR_SEQ: u8             = 26u8
const EXPR_AWAIT: u8           = 27u8
const EXPR_YIELD: u8           = 28u8
const EXPR_SPREAD: u8          = 29u8
const EXPR_SUPER: u8           = 30u8
const EXPR_IMPORT_CALL: u8     = 31u8
const EXPR_UNSUPPORTED: u8     = 32u8
const EXPR_HOLE: u8            = 33u8

// Stmt kinds
const STMT_BLOCK: u8       = 0u8
const STMT_EMPTY: u8       = 1u8
const STMT_EXPR: u8        = 2u8
const STMT_VAR: u8         = 3u8
const STMT_FUNC: u8        = 4u8
const STMT_CLASS: u8       = 5u8
const STMT_IF: u8          = 6u8
const STMT_WHILE: u8       = 7u8
const STMT_DO_WHILE: u8    = 8u8
const STMT_FOR: u8         = 9u8
const STMT_FOR_IN: u8      = 10u8
const STMT_FOR_OF: u8      = 11u8
const STMT_SWITCH: u8      = 12u8
const STMT_TRY: u8         = 13u8
const STMT_THROW: u8       = 14u8
const STMT_RETURN: u8      = 15u8
const STMT_BREAK: u8       = 16u8
const STMT_CONTINUE: u8    = 17u8
const STMT_LABELED: u8     = 18u8
const STMT_IMPORT: u8      = 19u8
const STMT_UNSUPPORTED: u8 = 20u8

// Pat kinds
const PAT_IDENT: u8  = 0u8
const PAT_ARRAY: u8  = 1u8
const PAT_OBJECT: u8 = 2u8
const PAT_ASSIGN: u8 = 3u8
const PAT_REST: u8   = 4u8
const PAT_EXPR: u8   = 5u8
const PAT_HOLE: u8   = 6u8

const VAR_VAR: u8   = 0u8
const VAR_LET: u8   = 1u8
const VAR_CONST: u8 = 2u8

// ObjProp / ClassMember kinds
const PROP_KIND_INIT: u8   = 0u8
const PROP_KIND_GET: u8    = 1u8
const PROP_KIND_SET: u8    = 2u8
const PROP_KIND_METHOD: u8 = 3u8
const PROP_KIND_SPREAD: u8 = 4u8
const PROP_KIND_FIELD: u8  = 5u8
const PROP_KIND_CTOR: u8   = 6u8

struct ExprNode {
    kind: u8
    pos: u32
    end_pos: u32
    op: u8               // TOK_* for unary/update/binary/logical/assign; flags bitmask for func/arrow/yield(1=delegate)/member(1=computed)
    flag_a: bool         // prefix (update), is_async (func/arrow), bool_val (BOOL), computed (member), delegate (yield*)
    flag_b: bool         // is_generator (func), expr_body (arrow), has_utf16 (STR)
    num_val: f64
    str_val: str         // ident, string, bigint digits, regexp pattern, unsupported node name
    raw_val: str         // regexp flags
    utf16_val: Vec<u16>
    a: u32               // left / callee / object / test / target / func_name_idx / tag / body_expr
    b: u32               // right / prop_expr / consequent / init / params_start / heritage / quasis_start
    c: u32               // alternate / args_start / body_start / members_start / exprs_start
    d: u32               // args_len / params_len / body_len / members_len / quasis_len
}

struct StmtNode {
    kind: u8
    pos: u32
    end_pos: u32
    sub_kind: u8         // VAR_VAR/LET/CONST; import_kind (0=default,1=ns,2=named,3=bare); func flags
    flag_a: bool         // is_async (func, for_await), has_catch_param (try)
    flag_b: bool         // is_generator (func), has_finally (try)
    str_val: str         // label / func_name / class_name / import_source / unsupported_name
    a: u32               // expr / test / init / decls_start / params_start / heritage / try_start / disc / body_stmt
    b: u32               // consequent / body_start / decls_len / params_len / members_start / try_len / cases_start / update / catch_pat
    c: u32               // alternate / body_len / members_len / catch_start / cases_len / right_expr / import_specs_start
    d: u32               // catch_len / finally_start / import_specs_len / loop_var_stmt
    e: u32               // finally_len / extra
}

struct PatNode {
    kind: u8
    pos: u32
    str_val: str         // ident name
    a: u32               // elems_start / props_start / left_pat / inner_pat / expr_id
    b: u32               // elems_len / props_len / default_expr
}

struct ObjPropNode {
    kind: u8             // PROP_KIND_*
    pos: u32
    computed: bool
    is_static: bool
    shorthand: bool
    key_str: str         // non-computed key name
    key_expr: u32        // computed key expr (AST_NONE if not computed)
    val_expr: u32        // value / method expr / field init / pat_id (in object destructuring)
}

struct VarDeclNode {
    pos: u32
    pat: u32             // PatNode index
    init: u32            // ExprNode index or AST_NONE
}

struct SwitchCaseNode {
    pos: u32
    test: u32            // ExprNode index or AST_NONE (default)
    stmts_start: u32
    stmts_len: u32
}

struct TemplateQuasiNode {
    cooked: str
    raw: str
    utf16_val: Vec<u16>
    has_utf16: bool
    cooked_invalid: bool
}

struct ImportSpecNode {
    imported: str        // "*" for namespace, "default" for default, else imported name
    local: str
    kind: u8             // 0=default, 1=ns, 2=named
}

struct AstArena {
    exprs: Vec<ExprNode>
    stmts: Vec<StmtNode>
    pats: Vec<PatNode>
    props: Vec<ObjPropNode>
    var_decls: Vec<VarDeclNode>
    cases: Vec<SwitchCaseNode>
    quasis: Vec<TemplateQuasiNode>
    import_specs: Vec<ImportSpecNode>
    id_pool: Vec<u32>    // contiguous slices of expr/stmt/pat indices!
}

struct Parser {
    lex: Lexer
    arena: AstArena
    depth: u32
    has_err: bool
    err: Diagnostic
    in_async: bool
    in_gen: bool
    in_loop: u32
    in_switch: u32
    allow_in: bool
}

struct ParseResult {
    ok: bool
    arena: AstArena
    body_start: u32
    body_len: u32
    error: Diagnostic
}
```
Helper pool convention: whenever an AST node stores a variable-length list (e.g. `args_start`/`args_len`, `stmts_start`/`stmts_len`, `elems_start`/`elems_len`, `params_start`/`params_len`, `props_start`/`props_len`), append all child IDs into a temporary `Vec<u32>` FIRST (because recursive parsing also appends to `id_pool`!), and ONLY THEN copy that `Vec<u32>` contiguously into `arena.id_pool` (or `arena.props`/`arena.var_decls`/`arena.cases`/`arena.quasis`/`arena.import_specs`) so the slice `[start .. start + len]` is guaranteed contiguous!
---

## Wave 3 Exact Shared VM & Built-in Contract (`namespace ps;`)

### Exact Structs Defined in `vm.blood` (used by ALL Wave 3 & Wave 4 files!)

```blood
struct BuiltinProtos {
    object_proto: u32
    function_proto: u32
    array_proto: u32
    string_proto: u32
    number_proto: u32
    boolean_proto: u32
    symbol_proto: u32
    bigint_proto: u32
    error_proto: u32
    type_error_proto: u32
    range_error_proto: u32
    syntax_error_proto: u32
    ref_error_proto: u32
    eval_error_proto: u32
    uri_error_proto: u32
    agg_error_proto: u32
    promise_proto: u32
    map_proto: u32
    set_proto: u32
    weakmap_proto: u32
    weakset_proto: u32
    date_proto: u32
    regexp_proto: u32
    iter_proto: u32
    iter_helper_proto: u32
    gen_proto: u32
    async_gen_proto: u32
    array_buffer_proto: u32
    data_view_proto: u32
    typed_array_proto: u32
    uint8_proto: u32
    int8_proto: u32
    uint8c_proto: u32
    int16_proto: u32
    uint16_proto: u32
    int32_proto: u32
    uint32_proto: u32
    float16_proto: u32
    float32_proto: u32
    float64_proto: u32
    bigint64_proto: u32
    biguint64_proto: u32
    buffer_proto: u32
    text_encoder_proto: u32
    text_decoder_proto: u32
    url_proto: u32
    search_params_proto: u32
    headers_proto: u32
}

const FRAME_NORMAL: u8    = 0u8
const FRAME_ASYNC: u8     = 1u8
const FRAME_GENERATOR: u8 = 2u8

struct Frame {
    proto_id: u32
    pc: u32
    base: u32            // stack index of local 0
    upvals: Vec<u32>
    hbase: u32           // first handler index belonging to this frame
    this_val: Slot
    callee_val: Slot
    argc: u32
    args_obj: i32        // -1 unless created lazily
    kind: u8             // FRAME_NORMAL / FRAME_ASYNC / FRAME_GENERATOR
    aux_id: u32          // coroutine_id or gen_obj_id
    is_ctor: bool
    ctor_obj: Slot
    is_base: bool        // stops vm_run_loop when returning
}

const JOB_REACTION: u8 = 0u8
const JOB_THENABLE: u8 = 1u8

struct Job {
    kind: u8
    reaction: Reaction
    is_reject: bool
    value: Slot
    promise_id: u32
    thenable: Slot
    then_fn: Slot
}

struct Coroutine {
    saved: SavedFrame
    promise_id: i32      // -1 for top-level program coroutine
    done: bool
    is_program: bool
}

const HOST_FLAG_SYNC: u32          = 0u32
const HOST_FLAG_ASYNC: u32         = 1u32
const HOST_FLAG_DURABLE: u32       = 2u32
const HOST_FLAG_IDEMPOTENT: u32    = 4u32
const HOST_FLAG_CONSTRUCTIBLE: u32 = 8u32

struct HostFnEntry {
    name: str
    arity: u32
    flags: u32
    cb_fn: u64
    user_data: u64
}

struct HostNsEntry {
    name: str
    keys_cb: u64
    resolve_cb: u64
    call_cb: u64
    user_data: u64
}

struct PendingHostCall {
    call_id: u64
    path: str
    args_json: str
    promise_id: u32
    flags: u32
    settled: bool
}

struct Vm {
    heap: Heap
    strs: StrTable
    gc: GcState
    meter: HeapMeter
    limits: Limits
    translate: TranslateCfg
    console: ConsoleState
    protos: BuiltinProtos
    program: ProgramData
    stack: Vec<Slot>
    frames: Vec<Frame>
    handlers: Vec<Handler>
    cells: Vec<Slot>
    globals: Map<u32, Slot>
    templates_cache: Vec<Slot>
    jobs: Vec<Job>
    jobs_head: u64
    coroutines: Vec<Coroutine>
    logs: Vec<str>
    log_bytes: u64
    dropped_logs: u64
    warnings: Vec<Diagnostic>
    host_fns: Vec<HostFnEntry>
    host_nss: Vec<HostNsEntry>
    pending_calls: Vec<PendingHostCall>
    next_call_id: u64
    has_exception: bool
    exception: Slot
    exception_offset: u32
    has_fatal: bool
    fatal: Diagnostic
    suspended: bool
    resumable: bool
    steps: u64
    start_ns: u64
    slice_start_ns: u64
    rng_state: u64
    program_done: bool
    program_result: Slot
    program_rejected: bool
    metadata_json: str
    native_depth: u32
    session_exports: Slot
}
```

### Exact Native ID Ranges
- `1..=99`: `promise.blood` (`prom_setup`, `prom_dispatch`)
- `100..=199`: `vm_iter.blood` (`iter_setup`, `iter_dispatch`)
- `200..=299`: `builtin_core.blood` (`bi_core_setup`, `bi_core_dispatch`)
- `300..=399`: `builtin_array.blood` (`bi_arr_setup`, `bi_arr_dispatch`)
- `400..=499`: `builtin_string_json.blood` (`bi_str_setup`, `bi_str_dispatch`)
- `500..=599`: `builtin_collections_date.blood` (`bi_col_setup`, `bi_col_dispatch`)
- `600..=699`: `builtin_typed.blood` (`bi_typed_setup`, `bi_typed_dispatch`)
- `700..=799`: `builtin_regexp_web.blood` (`bi_re_web_setup`, `bi_re_web_dispatch`)

### Exact Cross-Module Signatures
**From `vm.blood`:**
- `vm_new(limits: Limits, translate: TranslateCfg) -> Vm`
- `vm_init_builtins(mut vm: Vm)`
- `vm_load_program(mut vm: Vm, move prog: ProgramData)`
- `vm_run_program(mut vm: Vm)` (runs `protos[0]` + drains promise microtasks)
- `vm_resume_loop(mut vm: Vm)` (resumes execution loop until base frame finishes, throws uncaught, suspends, or hits fatal)
- `vm_call(mut vm: Vm, callee: Slot, this_val: Slot, args: Vec<Slot>) -> Option<Slot>` (returns `.None` if `vm.has_exception` or `vm.has_fatal`!)
- `vm_construct(mut vm: Vm, ctor: Slot, args: Vec<Slot>) -> Option<Slot>`
- `vm_throw(mut vm: Vm, err: Slot)`
- `vm_throw_err(mut vm: Vm, kind_name: str, msg: str)`
- `vm_throw_type(mut vm: Vm, msg: str)`
- `vm_throw_range(mut vm: Vm, msg: str)`
- `vm_throw_ref(mut vm: Vm, msg: str)`
- `vm_throw_syntax(mut vm: Vm, msg: str)`
- `vm_throw_uri(mut vm: Vm, msg: str)`
- `vm_make_error(mut vm: Vm, kind_name: str, msg: str) -> Slot`
- `vm_capture_stack(mut vm: Vm, err_obj_id: u32)`
- `vm_check_limits(mut vm: Vm, step_cost: u64) -> bool` (returns `false` on fatal limit exceeded!)
- `vm_collect_roots(vm: Vm) -> Vec<Slot>`
- `vm_gc_if_needed(mut vm: Vm)`
- `vm_check_heap_limit(mut vm: Vm) -> bool`
- `vm_define_native_method(mut vm: Vm, obj_id: u32, name: str, native_id: u32, data: i64, length: u8)`
- `vm_define_native_getter(mut vm: Vm, obj_id: u32, name: str, get_native_id: u32, get_data: i64, set_native_id: u32, set_data: i64)` (pass `0u32` for absent getter/setter)
- `vm_define_global(mut vm: Vm, name: str, val: Slot)`
- `vm_push_log(mut vm: Vm, line: str)`
- `vm_now_ms() -> i64` (epoch ms via `provide { std.sys.SystemTime } { std.sys.Time.now().ns / 1_000_000i64 }`)
- `vm_mono_ns() -> u64` (monotonic ns via `provide { std.sys.SystemClock } { std.sys.Clock.now() }`)
- `vm_next_rand_u64(mut vm: Vm) -> u64`
- `vm_host_call(mut vm: Vm, host_fn_idx: u32, args: Vec<Slot>) -> Slot` (stubbed in `vm.blood` or delegated to `host_invoke_fn` in Wave 4 — wait: for Wave 3 `blood check` to succeed BEFORE `host.blood` exists, `vm.blood` defines `vm_host_invoke_hook` OR Wave 3 includes a clean 20-line stub `host_call_bridge` inside `vm.blood` that Wave 4 replaces/wires! Even cleaner: `vm.blood` checks `host_fn_idx` and calls `host_invoke_fn(mut vm, host_fn_idx, args)` which we provide a tiny 10-line stub in `main.blood` during Wave 3 and replace with `host.blood` in Wave 4!)

**From `vm_ops.blood`:**
- `ops_truthy(vm: Vm, s: Slot) -> bool`
- `ops_typeof(mut vm: Vm, s: Slot) -> u32`
- `ops_is_callable(vm: Vm, s: Slot) -> bool`
- `ops_to_primitive(mut vm: Vm, s: Slot, hint: u8) -> Option<Slot>` (`HINT_DEFAULT=0u8, HINT_NUMBER=1u8, HINT_STRING=2u8`)
- `ops_to_number(mut vm: Vm, s: Slot) -> Option<f64>`
- `ops_to_numeric(mut vm: Vm, s: Slot) -> Option<Slot>`
- `ops_to_string(mut vm: Vm, s: Slot) -> Option<u32>`
- `ops_to_prop_key(mut vm: Vm, s: Slot) -> Option<PropKey>`
- `ops_to_object(mut vm: Vm, s: Slot) -> Option<u32>`
- `ops_add(mut vm: Vm, a: Slot, b: Slot) -> Option<Slot>`
- `ops_sub/mul/div/mod/pow(mut vm: Vm, a: Slot, b: Slot) -> Option<Slot>`
- `ops_bitop(mut vm: Vm, op: u8, a: Slot, b: Slot) -> Option<Slot>`
- `ops_strict_eq(vm: Vm, a: Slot, b: Slot) -> bool`
- `ops_loose_eq(mut vm: Vm, a: Slot, b: Slot) -> Option<bool>`
- `ops_lt(mut vm: Vm, a: Slot, b: Slot) -> Option<bool>`
- `ops_le(mut vm: Vm, a: Slot, b: Slot) -> Option<bool>`
- `ops_in(mut vm: Vm, key: Slot, obj: Slot) -> Option<bool>`
- `ops_instanceof(mut vm: Vm, lhs: Slot, rhs: Slot) -> Option<bool>`
- `ops_get_prop(mut vm: Vm, obj: Slot, key: u32, is_sym: bool) -> Option<Slot>`
- `ops_set_prop(mut vm: Vm, obj: Slot, key: u32, is_sym: bool, val: Slot) -> bool`
- `ops_del_prop(mut vm: Vm, obj: Slot, key: u32, is_sym: bool) -> Option<bool>`
- `ops_get_elem(mut vm: Vm, obj: Slot, key: Slot) -> Option<Slot>`
- `ops_set_elem(mut vm: Vm, obj: Slot, key: Slot, val: Slot) -> bool`
- `ops_del_elem(mut vm: Vm, obj: Slot, key: Slot) -> Option<bool>`
- `ops_get_super(mut vm: Vm, home: Slot, recv: Slot, key: Slot) -> Option<Slot>`
- `ops_set_super(mut vm: Vm, home: Slot, recv: Slot, key: Slot, val: Slot) -> bool`
- `ops_own_keys_canonical(vm: Vm, obj_id: u32, include_non_enum: bool, include_syms: bool) -> Vec<PropKey>`
- `ops_define_class(mut vm: Vm, ctor: Slot, parent: Slot, has_parent: bool) -> Option<Slot>`
- `ops_define_method(mut vm: Vm, target: Slot, key: PropKey, fn_slot: Slot, flags: u8) -> bool`
- `ops_obj_rest(mut vm: Vm, src: Slot, excluded_arr: Slot) -> Option<Slot>`
- `ops_object_spread(mut vm: Vm, target: Slot, src: Slot) -> bool`
- `ops_array_spread(mut vm: Vm, arr: Slot, iterable: Slot) -> bool`
- `ops_value_to_json(mut vm: Vm, s: Slot, max_depth: u32) -> Result<str, Diagnostic>`

**From `vm_iter.blood`:**
- `iter_setup(mut vm: Vm)`
- `iter_dispatch(mut vm: Vm, native_id: u32, data: i64, this_val: Slot, args: Vec<Slot>, is_ctor: bool) -> Slot`
- `iter_get(mut vm: Vm, iterable: Slot) -> Option<Slot>`
- `iter_get_async(mut vm: Vm, iterable: Slot) -> Option<Slot>`
- `iter_next(mut vm: Vm, iter: Slot, send_val: Slot) -> Option<(Slot, bool)>`
- `iter_close(mut vm: Vm, iter: Slot)`
- `iter_for_in_keys(mut vm: Vm, obj: Slot) -> Slot`
- `iter_gen_resume(mut vm: Vm, gen_obj_id: u32, req_kind: u8, arg: Slot) -> Slot`
- `iter_make_result(mut vm: Vm, val: Slot, done: bool) -> Slot`

**From `promise.blood`:**
- `prom_setup(mut vm: Vm)`
- `prom_dispatch(mut vm: Vm, native_id: u32, data: i64, this_val: Slot, args: Vec<Slot>, is_ctor: bool) -> Slot`
- `prom_new(mut vm: Vm) -> u32`
- `prom_resolve(mut vm: Vm, pid: u32, val: Slot)`
- `prom_reject(mut vm: Vm, pid: u32, reason: Slot)`
- `prom_then(mut vm: Vm, pid: u32, on_f: Slot, on_r: Slot) -> u32`
- `prom_enqueue_await(mut vm: Vm, awaited: Slot, coro_id: u32)`
- `prom_drain_jobs(mut vm: Vm)`

**From the 6 builtin modules:**
- `bi_core_setup(mut vm: Vm)`, `bi_core_dispatch(mut vm: Vm, native_id: u32, data: i64, this_val: Slot, args: Vec<Slot>, is_ctor: bool) -> Slot`
- `bi_arr_setup(mut vm: Vm)`, `bi_arr_dispatch(...) -> Slot`
- `bi_str_setup(mut vm: Vm)`, `bi_str_dispatch(...) -> Slot`, `bi_json_parse_str(mut vm: Vm, text: str) -> Option<Slot>`, `bi_json_stringify_slot(mut vm: Vm, val: Slot, max_depth: u32) -> Option<str>`
- `bi_col_setup(mut vm: Vm)`, `bi_col_dispatch(...) -> Slot`
- `bi_typed_setup(mut vm: Vm)`, `bi_typed_dispatch(...) -> Slot`, `bi_typed_get_elem(vm: Vm, obj_id: u32, idx: u64) -> Option<Slot>`, `bi_typed_set_elem(mut vm: Vm, obj_id: u32, idx: u64, val: Slot) -> bool`
- `bi_re_web_setup(mut vm: Vm)`, `bi_re_web_dispatch(...) -> Slot`, `bi_re_exec_at(mut vm: Vm, re_obj_id: u32, hay_id: u32, start_u16: u64) -> Option<Slot>` (returns match array or `SLOT_NULL`), `bi_re_new(mut vm: Vm, pat_id: u32, flags: u8) -> Option<Slot>`
---

## Wave 4 Exact Shared Host, Snapshot, Runtime & C11 ABI Contract (`namespace ps;`)

### 1. `host.blood` (`extern service PsHostAbi` + `host_*`)
Callback return code convention (between Blood `@indirect` and C/Rust host):
- `>= 0`: success! Return value is the number of UTF-8 JSON bytes written into `out_buf` (representing the JS return value).
  - If `(flags & HOST_FLAG_ASYNC) != 0`: wraps the returned value in a fulfilled `Promise`!
- `PS_CB_ERR_TYPE = -1i64`: throw `TypeError` (message = bytes written in `out_buf` up to first `\0`, or default message)
- `PS_CB_ERR_HOST = -2i64`: throw host `Failure` (`kind = "HostFailure"`, message = bytes in `out_buf` up to first `\0` or `"Host failure"`)
- `PS_CB_ERR_NOT_FOUND = -3i64`: throw host `Failure` (`kind = "NotFound"`, message = bytes in `out_buf` up to first `\0` or `"Not found"`)
- `PS_CB_ERR_RANGE = -4i64`: throw `RangeError`
- `PS_CB_ERR_GENERIC = -5i64`: throw `Error`
- `PS_CB_ERR_CUSTOM_BASE = -10i64`: `out_buf` contains `"<Kind>\n<Message>"` (custom host failure kind!)
- `PS_CB_SUSPEND = -100i64`: durable/async pending call! VM creates a pending `Promise`, appends a `PendingHostCall` to `vm.pending_calls`, returns the `Promise` to JS, and when `vm.resumable` is true marks `vm.suspended = true` once microtasks drain (or if not resumable, records unhandled/pending).
- Note on `out_buf` error message length: if return code is `< 0` and `!= PS_CB_SUSPEND`, C/Rust writes NUL-terminated UTF-8 message into `out_buf` (starting at byte 0; Blood scans up to first `0u8` byte or `out_buf.len`).
- Special return code for `ns_keys` callback:
  - `>= 0`: number of bytes written to `out_buf` as a JSON array of strings (e.g. `["echo","fail","git","upload"]`)
  - `< 0`: error (`PS_CB_ERR_NOT_FOUND = -3i64` with NUL-terminated message in `out_buf`).

```blood
const PS_CB_ERR_TYPE: i64      = -1i64
const PS_CB_ERR_HOST: i64      = -2i64
const PS_CB_ERR_NOT_FOUND: i64 = -3i64
const PS_CB_ERR_RANGE: i64     = -4i64
const PS_CB_ERR_GENERIC: i64   = -5i64
const PS_CB_ERR_CUSTOM: i64    = -10i64
const PS_CB_SUSPEND: i64       = -100i64

extern service PsHostAbi {
    @indirect fn invoke(
        fp: u64,
        user_data: u64,
        call_id: u64,
        path: [u8],
        args_json: [u8],
        lent_bytes: [u8],
        lent_elem_kind: u32,
        mut out_buf: [u8],
    ) -> i64;
    @indirect fn ns_keys(
        fp: u64,
        user_data: u64,
        path: [u8],
        mut out_buf: [u8],
    ) -> i64;
}
```
Required public functions in `host.blood`:
- `host_invoke_fn(mut vm: Vm, host_fn_idx: u32, args: Vec<Slot>) -> Slot needs { std.sys.Clock, std.sys.Time }`
- `host_ns_get(mut vm: Vm, ns_obj_id: u32, name: str) -> Option<Slot> needs { std.sys.Clock, std.sys.Time }`
- `host_ns_keys(mut vm: Vm, ns_obj_id: u32) -> Option<Vec<str>> needs { std.sys.Clock, std.sys.Time }`
- `host_install_all(mut vm: Vm, fns: Vec<HostFnEntry>, nss: Vec<HostNsEntry>, bindings_json: str) -> Option<str> needs { std.sys.Clock, std.sys.Time }`
- `host_resume_call(mut vm: Vm, call_id: u64, is_err: bool, err_kind: str, val_json: str) -> Option<str> needs { std.sys.Clock, std.sys.Time }`
- `host_pending_call_json(vm: Vm) -> str` (returns `""` if no unsettled pending call, else `{"call_id":N,"path":"...","args":[...]}`)
- `host_install_native_bench_tools(mut vm: Vm)` (installs pure-Blood native `tools` namespace `{echo, fail, git: {status}, upload}` with zero C-ABI crossing for `main.blood --bench`!)

### 2. `snapshot.blood` (`snap_*`)
- `snap_to_bytes(vm: Vm) -> Result<Vec<u8>, str>` (magic `"PSB1"` + u32 version=1 + u64 fnv1a_checksum + JSON state payload; refuses if fatal or unserializable)
- `snap_from_bytes(bytes: [u8], limits: Limits, translate: TranslateCfg) -> Result<Vm, str> needs { std.sys.Clock, std.sys.Time }`

### 3. `runtime.blood` (`PsRuntime`, `rt_*`)
```blood
struct PsRuntime {
    limits: Limits
    translate: TranslateCfg
    host_fns: Vec<HostFnEntry>
    host_nss: Vec<HostNsEntry>
    bindings_json: str
    compiled: Vec<ProgramData>
    last_outcome: OutcomeData
    last_outcome_json: str
    has_active_vm: bool
    active_vm: Vm
    is_session: bool
    last_heap_bytes: u64
    closed: bool
}
```
Required public functions in `runtime.blood`:
- `rt_new() -> PsRuntime needs { std.sys.Clock, std.sys.Time }`
- `rt_set_limits(mut rt: PsRuntime, lim: Limits) -> Option<str>`
- `rt_set_translate(mut rt: PsRuntime, t: TranslateCfg)`
- `rt_register_host_fn(mut rt: PsRuntime, name: str, arity: u32, flags: u32, cb_fn: u64, user_data: u64)`
- `rt_register_namespace(mut rt: PsRuntime, name: str, keys_cb: u64, resolve_cb: u64, call_cb: u64, user_data: u64)`
- `rt_set_bindings_json(mut rt: PsRuntime, json: str)`
- `rt_compile(mut rt: PsRuntime, source: str) -> Result<u32, Diagnostic>`
- `rt_eval(mut rt: PsRuntime, source: str) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_eval_compiled(mut rt: PsRuntime, prog_id: u32) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_eval_resumable(mut rt: PsRuntime, source: str) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_pending_call_json(rt: PsRuntime) -> str`
- `rt_resume_call(mut rt: PsRuntime, call_id: u64, is_err: bool, err_kind: str, val_json: str) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_snapshot_to_bytes(rt: PsRuntime) -> Result<Vec<u8>, str>`
- `rt_snapshot_from_bytes(mut rt: PsRuntime, bytes: [u8]) -> Option<str> needs { std.sys.Clock, std.sys.Time }`
- `rt_session_start(mut rt: PsRuntime, source: str) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_session_call(mut rt: PsRuntime, name: str, args_json: str) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_session_eval_module(mut rt: PsRuntime, name: str, source: str) -> OutcomeData needs { std.sys.Clock, std.sys.Time }`
- `rt_heap_bytes(rt: PsRuntime) -> u64`
- `rt_gc_collect(mut rt: PsRuntime) -> u64`
- `rt_outcome_envelope(rt: PsRuntime) -> str` (returns `rt.last_outcome_json`; for suspended resumable runs emits `{"ok":true,"suspended":true,"pending":<pending_json>,"logs":[...],"warnings":[...],"truncated":false,"metadata":null}`!)

### 4. Exact C11 ABI (`abi.blood` -> `psychoscript_blood.h`)
Error codes returned by `ps_*` (`i32` / `i64`):
- `0` (or `>= 0` byte count / program ID): success
- `PS_ERR_HANDLE = -1`: invalid / closed / 0 handle
- `PS_ERR_BUSY = -2`: handle currently in use on another thread
- `PS_ERR_ARG = -3`: invalid argument (bad limits, bad UTF-8, bad prog_id, etc.)
- `PS_ERR_STATE = -4`: invalid state (e.g. not suspended, not a session, no pending call)
- `PS_ERR_OVERFLOW = -5`: output length exceeds INT64_MAX

Exact exported symbols (all `@export("ps_*")`, zero traps, `provide { std.sys.SystemClock, std.sys.SystemTime }`):
1. `ps_abi_version() -> u32` (returns `1u32`)
2. `ps_runtime_new() -> u64` (`std.hot.box_new_shared<PsRuntime>`)
3. `ps_runtime_free(rt: u64)` (`try_box_into_inner`)
4. `ps_runtime_set_limits(rt: u64, max_steps: u64, timeout_ms: u64, max_heap_bytes: u64, max_value_depth: u32, max_output_bytes: u64, max_source_bytes: u64, slice_ms: u64) -> i32` (`0` means unset/default; `u64::MAX` / `u32::MAX` means invalid explicit 0! Wait: cleaner convention: `0` = unset/default, EXCEPT pass a `flags: u32` bitmask OR treat `0` as unset and add explicit `limits_flags: u32`! YES! Adding `flags: u32` bitmask: bit0=max_steps, bit1=timeout_ms, bit2=max_heap_bytes, bit3=max_value_depth, bit4=max_output_bytes, bit5=max_source_bytes, bit6=slice_ms allows testing invalid `0` limits too!)
   - Exact signature: `ps_runtime_set_limits(rt: u64, flags: u32, max_steps: u64, timeout_ms: u64, max_heap_bytes: u64, max_value_depth: u32, max_output_bytes: u64, max_source_bytes: u64, slice_ms: u64) -> i32`
5. `ps_runtime_set_translate(rt: u64, functions_mode: u32, promises_mode: u32) -> i32`
6. `ps_runtime_register_host_fn(rt: u64, name: [u8], arity: u32, flags: u32, cb_fn: u64, user_data: u64) -> i32`
7. `ps_runtime_register_namespace(rt: u64, name: [u8], keys_cb: u64, resolve_cb: u64, call_cb: u64, user_data: u64) -> i32`
8. `ps_runtime_set_bindings_json(rt: u64, json: [u8]) -> i32`
9. `ps_runtime_eval(rt: u64, source: [u8], mut out_buf: [u8]) -> i64` (writes min(total, out_buf.len) bytes of outcome JSON envelope, returns total bytes needed; if caller needs larger buffer, call `ps_runtime_last_outcome` without re-evaluating!)
10. `ps_runtime_last_outcome(rt: u64, mut out_buf: [u8]) -> i64`
11. `ps_runtime_compile(rt: u64, source: [u8]) -> i64` (returns `prog_id >= 0`, or `-3` on compile error with Diagnostic stored in `last_outcome`!)
12. `ps_runtime_eval_compiled(rt: u64, prog_id: u32, mut out_buf: [u8]) -> i64`
13. `ps_runtime_eval_resumable(rt: u64, source: [u8], mut out_buf: [u8]) -> i64`
14. `ps_runtime_pending_call(rt: u64, mut out_buf: [u8]) -> i64`
15. `ps_runtime_resume_call(rt: u64, call_id: u64, is_err: u32, err_kind: [u8], val_json: [u8], mut out_buf: [u8]) -> i64`
16. `ps_runtime_snapshot_to_bytes(rt: u64, mut out_buf: [u8]) -> i64`
17. `ps_runtime_snapshot_from_bytes(rt: u64, snap: [u8]) -> i32`
18. `ps_session_start(rt: u64, source: [u8], mut out_buf: [u8]) -> i64`
19. `ps_session_call(rt: u64, name: [u8], args_json: [u8], mut out_buf: [u8]) -> i64`
20. `ps_session_eval_module(rt: u64, name: [u8], source: [u8], mut out_buf: [u8]) -> i64`
21. `ps_runtime_heap_bytes(rt: u64) -> u64`
22. `ps_runtime_gc_collect(rt: u64) -> u64`