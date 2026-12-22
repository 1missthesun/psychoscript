# PsychoScript (Blood) Architecture & Contracts

The `blood/` workspace is split along real capability and FFI boundaries. Use `blood map` and `blood show` to inspect live declarations and field layouts rather than copying full struct inventories here.

## Workspace Packages (`workspace.blood`)

| Package | Path | Namespace | Capabilities | FFI | Role |
| --- | --- | --- | --- | --- | --- |
| `psychoscript` | `psychoscript/` | `ps` | `[]` (`test_caps: [.Clock]`) | none | Pure-Blood VM, compiler, parser, GC, snapshots, `ps.run_pure*`, `ps.compile_*`, `ps.OsAbi`, `ps.NoOs`, and internal `ps.abi_*` helpers (`PsRuntime` stays opaque). |
| `psychoscript.host` | `psychoscript/host/` | `ps.host` | `[.Fs, .Env, .Random, .Process, .Net]` | none | Pure-Blood `std.sys.*` OS leaves, `ps.StdSysOs`, and `ps.run*` entry points. |
| `psychoscript.ffi` | `psychoscript/ffi/` | `ps.ffi` | `[.Fs, .Env, .Random, .Net, .Process, .Clock]` | `ps_*` (`c/host_trampoline.c`, Linux/macOS) | C11 shared library (`ps_*`), `ps.PsHostAbi`, `ps.CAbiOs`, and `ps.DirectOs` / `ps.run_direct*` (via `std.sys.spawn_io`). |
| `psychoscript-cli` | `psychoscript-cli/` | `ps_cli` | `[.Fs, .Env, .Stdio, .Clock, .Random, .Net, .Process]` | none | Native CLI (`ps_cli.main`) wired to `ps.StdSysOs`. |

Internal splits inside `psychoscript/src/` are plain subfolders sharing the flat `namespace ps` (no nested `package.blood` for internal organization).

## Blood `0.0.18` Conventions

1. **Zero `unsafe`**, **zero `.copy()`** (use `.clone()` for heap owners; use `@derive(Copy)` for bitwise-copy value types), and **zero `let mut`** (locals are mutable by default until borrowed).
2. **Explicit visibility (pre-Option 1B):** write `pub` on exported items and exported `pub struct` fields, and `priv` on hidden items and fields. Do not leave new internal helpers bare. `priv` top-level functions are visible across sibling files in the same package/namespace (each qualified name is unique per package), whereas a `priv` companion method (`priv fn Type.helper`) is visible only in its declaring file.
3. **Syntax:** omit trailing `;` (including `namespace` headers), omit redundant types and numeric suffixes where context fixes them, write leading-dot variants (`.Some(x)`, `.None`, `.Ok(x)`, `.Err(e)`), use `//` / `///` comments only (no `/* */`), and use `.len()` rather than the legacy `.len` field form.
4. **Numeric casts & overflow:** no `as` casts (use `.to_u8()`, `.to_u32()`, `.to_u64()`, `.to_i32()`, `.to_i64()`, `.to_f64()`). Integer arithmetic traps on overflow by default; annotate intentional wrapping/bit-level routines with `@overflow(wrap)` and mask shift counts. `f64.to_i32()` / `to_i64()` saturate (`NaN -> 0`), and `f64.min` / `f64.max` skip `NaN`, so JS bitwise and `Math.min` / `Math.max` semantics go through `vm/value.blood`.
5. **Strings & collections:** no `+` on `str` (use `s.push(t)`, `std.bytes.Bytes`, or interpolation `"$a$b"`). Indexing `v[i]` yields a view (`v[i].field = x` edits in place); `for x in xs` borrows, `for x in mut xs` mutates in place, and `for x in move xs` consumes a `Vec`.
6. **Effects & portability:** runtime state consists of plain owned values (`Vec`, `Map`, `Bytes`, `str`, scalars — no host pointers, no user globals, no stored closures, no `linear` handles inside VM state) so snapshots stay portable. Keep I/O behind services (`ps.Host`, `ps.Secrets`, `ps.OsAbi`, `ps.CodeStore`, `std.sys.*`) wired at the entry point.

## High-Level Pipeline (`psychoscript/src/`)

1. **Frontend:** `parser/typescript.blood` (type stripping), `parser/lexer.blood`, `parser/expr.blood`, `parser/stmt.blood`, `compiler/esm.blood` (ESM-to-CJS lowering), `compiler.blood`, `compiler/bytecode.blood`, `compiler/compiled.blood` (immutable `ps.Compiled` images and `ps.CodeStore`).
   - Each instruction (`Inst`) is three fixed words (`op: u8`, `a: u32`, `b: u32`) with parallel source byte offsets (`FuncProto.pos`) for diagnostics and stack traces.
2. **Value & Heap Representation:** `vm/value.blood`, `strings.blood`, `vm/heap.blood`, `vm/gc.blood`, `labels.blood`.
   - `Slot` (`@derive(Copy)`) is a 64-bit NaN-boxed value. Raw bits below `TAG_BASE` (`0xfff6_0000_0000_0000`) are IEEE-754 `f64` numbers; every `NaN` is canonicalized to `SLOT_NAN` (`0x7ff8_0000_0000_0000`) on entry so negative `NaN` payloads cannot spoof a tag.
   - High 16-bit tags (`TAG_SHIFT = 48`):
     - `0xfff6` `TAG_LBL` (labeled value)
     - `0xfff7` `TAG_TOKEN`
     - `0xfff8` `TAG_BIG` (BigInt)
     - `0xfff9` `TAG_UNDEF`
     - `0xfffa` `TAG_NULL`
     - `0xfffb` `TAG_BOOL`
     - `0xfffc` `TAG_STR`
     - `0xfffd` `TAG_OBJ`
     - `0xfffe` `TAG_SYM`
     - `0xffff` `TAG_UNINIT` (TDZ)
   - Heap objects, strings, BigInts, symbols, and labels live in flat `Vec` arenas indexed by `u32` IDs and are traced/swept by `vm/gc.blood`.
3. **VM & Built-ins:** `vm.blood`, `vm/ops.blood`, `vm/iter.blood`, `vm/promise.blood`, `builtin/*.blood`, `perf/simd.blood`, `perf/json.blood`.
   - Native built-in ID ranges:
     - `1..=99`: `vm/promise.blood` (`Promise` and microtask jobs)
     - `100..=199`: `vm/iter.blood` (iterators and generators)
     - `200..=299`: `builtin/core.blood`
     - `300..=399`: `builtin/array.blood`
     - `400..=499`: `builtin/string.blood`, `builtin/json.blood`
     - `500..=599`: `builtin/collections.blood`, `builtin/bigint.blood`, `builtin/date.blood`
     - `600..=699`: `builtin/typed.blood`
     - `700..=799`: `builtin/regexp.blood`, `builtin/web.blood`
4. **Standard Library Host Modules (`psychoscript-std`):** `std/host.blood`, `std/fetch.blood` (SSRF `HttpScope`, URL/proxy helpers, and `fetch`), `std/seal.blood`, `std/crypto.blood` (delegating to `std.crypto.*` with only Salsa20/XSalsa20-Poly1305 glue retained), `std/zip.blood` (delegating RFC 1951 deflate/inflate to `std.compress.deflate.*`).
5. **Runtime, Snapshots & Entry Points:** `runtime.blood`, `snapshot.blood` (facade over `snapshot/{encode,decode}.blood`), `diagnostic.blood`, `host.blood`, `os_abi.blood`, `api.blood`, `abi_support.blood`, plus `psychoscript/host/src/host.blood`, `psychoscript/ffi/src/{c_abi_os,abi}.blood`, and `psychoscript-cli/src/main.blood`.

## Native Blood API & OS Service Split

- **`api.blood` & `compiler/compiled.blood`:** expose the in-process Blood API under `ps.*` (`ps.Value`, `ps.Labels`, `ps.Host`, `ps.Secrets`, `ps.CodeStore`, `ps.Limits`, `ps.RunSpec`, `ps.Script`, `ps.Compiled`, `ps.Outcome`, `ps.run_pure*`, `ps.compile_script`, `ps.compile_module`), with default/no-op layers (`ps.NoHost`, `ps.InternalSecrets`, `ps.NoCodeStore`) and an in-memory code cache (`ps.CodeStoreMem`).
- **`os_abi.blood` (`service ps.OsAbi`):** decouples VM execution and `psychoscript-std` from OS layers and `extern service ps.PsHostAbi`:
  - `ps.NoOs` (`psychoscript`): zero OS capabilities (used by `ps.run_pure*`).
  - `ps.StdSysOs` (`psychoscript.host`): pure Blood over `std.sys.{Fs, Env, Random, Process, Net, Dns}` using `std.sys.Process.run_status` (zero FFI; used by `ps.run*` and `psychoscript-cli`).
  - `ps.DirectOs` (`psychoscript.ffi`): shares `psychoscript.host`'s OS leaves and enables piped `stdin` and raw-byte capture via `std.sys.spawn_io` (used by `ps.run_direct*`; kept separate while Blood `0.0.18` leaves `std.sys.spawn_io` outside `std_cap_host_reach_boundary`).
  - `ps.CAbiOs` (`psychoscript.ffi`): forwards C-ABI host callbacks and `>64 KiB` replies through `ps.PsHostAbi` while sharing `psychoscript.host`'s `std.sys.*` OS leaves and `std.sys.spawn_io` (used by `psychoscript/ffi/src/abi.blood`).

## Portable Snapshots (`snapshot.blood`)

A snapshot is a 16-byte little-endian header followed by a UTF-8 JSON payload:

```text
"PSB1" | version: u32 (1) | checksum: u64 (FNV-1a of payload) | payload (UTF-8 JSON)
```

Compiled bytecode never crosses the wire. The payload stores source text, module name, and a source FNV-1a checksum alongside the arena-indexed VM state, and restore recompiles the source after re-placing strings at their original IDs and checking the built-in heap watermark.

## Host Callback Return Codes (`host.blood`)

- `>= 0`: UTF-8 JSON byte count written to `out_buf` (wrapped in a fulfilled `Promise` when `HOST_FLAG_ASYNC` is set).
- `-1` (`PS_CB_ERR_TYPE`): throw `TypeError`.
- `-2` (`PS_CB_ERR_HOST`): throw `HostFailure`.
- `-3` (`PS_CB_ERR_NOT_FOUND`): throw `NotFound`.
- `-4` (`PS_CB_ERR_RANGE`): throw `RangeError`.
- `-5` (`PS_CB_ERR_GENERIC`): throw `Error`.
- `-10` (`PS_CB_ERR_CUSTOM`): throw custom failure (`"Kind\nMessage"` in `out_buf`).
- `-100` (`PS_CB_SUSPEND`): suspend on a durable pending host call.
- `-101` (`PS_CB_INTERRUPT`): interrupt execution.
- `-102` (`PS_CB_TLS_REPLY`): read a `>64 KiB` answer staged via `ps_host_write_reply`.

## C11 ABI (`psychoscript/ffi/src/abi.blood` -> `psychoscript_blood.h`)

ABI version is `1` (`ps_abi_version`). Each runtime handle is a `std.hot` shared box around the opaque `ps.PsRuntime`, claimed exclusively for the duration of a call. `psychoscript/ffi/c/host_trampoline.c` (260 lines, standard C11 headers only) contains only the 6 indirect callback trampolines, the 3 thread-local `>64 KiB` reply helpers, and the 11 `PS_GUARD` wrappers translating Blood `0.0.18`'s public `--cdylib` trap API (`blood_cdylib_last_trap()` / `blood_last_trap_msg()`) to `PS_ERR_TRAP` (`-6`). Negative status codes:

- `-1` (`PS_ERR_HANDLE`): invalid, zero, or closed handle.
- `-2` (`PS_ERR_BUSY`): handle is currently borrowed on another thread.
- `-3` (`PS_ERR_ARG`): invalid argument (unknown flag, invalid UTF-8, bad limit, invalid program ID).
- `-4` (`PS_ERR_STATE`): invalid state (not suspended, not a session, no pending call).
- `-5` (`PS_ERR_OVERFLOW`): output length exceeds `INT64_MAX`.
- `-6` (`PS_ERR_TRAP`): Blood runtime trap caught at the `--cdylib` boundary (read details via `ps_last_trap_error`).

Functions that write variable-length output copy `min(total, out_buf.len)` bytes and return `total` so callers can size and fetch the full payload via `ps_runtime_last_outcome` (or retry the read for snapshots/pending calls) without re-evaluating.

### Exported Entry Points (34 public `ps_*`)

- **Lifecycle & memory:** `ps_abi_version`, `ps_runtime_new`, `ps_runtime_free`, `ps_runtime_heap_bytes`, `ps_runtime_gc_collect`.
- **Configuration & hooks:** `ps_runtime_set_limits`, `ps_runtime_set_limits_ext`, `ps_runtime_set_limit_names`, `ps_runtime_set_max_array_length`, `ps_runtime_set_translate`, `ps_runtime_set_typescript`, `ps_runtime_set_plan_mode`, `ps_runtime_set_bindings_json`, `ps_runtime_register_host_fn`, `ps_runtime_register_namespace`, `ps_runtime_set_label_hook`, `ps_runtime_set_derive_hook`, `ps_runtime_set_module_hook`, `ps_runtime_enable_std`, `ps_host_write_reply`.
- **Evaluation & compilation:** `ps_runtime_compile`, `ps_runtime_eval`, `ps_runtime_eval_compiled`, `ps_runtime_eval_resumable`, `ps_runtime_last_outcome`, `ps_runtime_pending_call`, `ps_runtime_resume_call`.
- **Snapshots:** `ps_runtime_snapshot_to_bytes`, `ps_runtime_snapshot_from_bytes`.
- **Sessions:** `ps_session_start`, `ps_session_call`, `ps_session_eval_module`.
- **Trap diagnostics:** `ps_last_trap_error`, `ps_runtime_trap_self_test`.

Eleven private `ps__inner_*` symbols stay hidden for the `c/host_trampoline.c` trap-guard wrapper (`PS_GUARD`) and are not part of the public embedder contract. See the generated `psychoscript_blood.h` and `blood/crates/psychoscript-blood/src/ffi.rs` for exact C/Rust signatures.