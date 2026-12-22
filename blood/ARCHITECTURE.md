# PsychoScript (Blood) Architecture & Contracts

All files in `blood/psychoscript/src/` currently share the flat `namespace ps`. Use `blood map` and `blood show` to inspect live declarations and field layouts rather than copying full struct inventories here.

## Blood `0.0.18` Conventions

1. **Zero `unsafe`**, **zero `.copy()`** (use `.clone()` for heap owners; use `@derive(Copy)` for bitwise-copy value types), and **zero `let mut`** (locals are mutable by default until borrowed).
2. **Explicit visibility (pre-Option 1B):** write `pub` on exported items and exported `pub struct` fields, and `priv` on hidden items and fields. Do not leave new internal helpers bare. Note that `priv` top-level functions are visible across sibling files in the same package/namespace (and each qualified name must be unique per package), whereas a `priv` companion method (`priv fn Type.helper`) is visible only in its declaring file.
3. **Syntax:** omit trailing `;` (including `namespace ps`), omit redundant types and numeric suffixes where context fixes them, write leading-dot variants (`.Some(x)`, `.None`, `.Ok(x)`, `.Err(e)`), use `//` / `///` comments only (no `/* */`), and use `.len()` rather than the legacy `.len` field form.
4. **Numeric casts & overflow:** no `as` casts (use `.to_u8()`, `.to_u32()`, `.to_u64()`, `.to_i32()`, `.to_i64()`, `.to_f64()`). Integer arithmetic traps on overflow by default; annotate intentional wrapping/bit-level routines with `@overflow(wrap)` and mask shift counts. `f64.to_i32()` / `to_i64()` saturate (`NaN -> 0`), and `f64.min` / `f64.max` skip `NaN`, so JS bitwise and `Math.min` / `Math.max` semantics go through the helpers in `value.blood`.
5. **Strings & collections:** no `+` on `str` (use `s.push(t)`, `std.bytes.Bytes`, or interpolation `"$a$b"`). Indexing `v[i]` yields a view (`v[i].field = x` edits in place); `for x in xs` borrows, `for x in mut xs` mutates in place, and `for x in move xs` consumes a `Vec`.
6. **Effects & portability:** runtime state consists of plain owned values (`Vec`, `Map`, `Bytes`, `str`, scalars — no host pointers, no user globals, no stored closures, no `linear` handles inside VM state) so snapshots stay portable. Keep I/O behind services (`ps.Host`, `ps.Secrets`, `ps.OsAbi`, `ps.CodeStore`, `std.sys.*`) wired at the entry point.

## High-Level Pipeline

1. **Frontend:** `typescript.blood` (type stripping), `lexer.blood`, `parser_expr.blood`, `parser_stmt.blood`, `esm.blood` (ESM-to-CJS lowering), `compiler.blood`, `bytecode.blood`, `compiled.blood` (immutable `ps.Compiled` images and `ps.CodeStore`).
   - Each instruction (`Inst`) is three fixed words (`op: u8`, `a: u32`, `b: u32`) with parallel source byte offsets (`FuncProto.pos`) for diagnostics and stack traces.
2. **Value & Heap Representation:** `value.blood`, `strings.blood`, `heap.blood`, `gc.blood`, `labels.blood`.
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
   - Heap objects, strings, BigInts, symbols, and labels live in flat `Vec` arenas indexed by `u32` IDs and are traced/swept by `gc.blood`.
3. **VM & Built-ins:** `vm.blood`, `vm_ops.blood`, `vm_iter.blood`, `promise.blood`, `builtin_*.blood`, `perf_data_simd.blood`, `perf_data_json.blood`.
   - Native built-in ID ranges:
     - `1..=99`: `promise.blood` (`Promise` and microtask jobs)
     - `100..=199`: `vm_iter.blood` (iterators and generators)
     - `200..=299`: `builtin_core.blood`
     - `300..=399`: `builtin_array.blood`
     - `400..=499`: `builtin_string_json.blood`
     - `500..=599`: `builtin_collections_date.blood`
     - `600..=699`: `builtin_typed.blood`
     - `700..=799`: `builtin_regexp_web.blood`
4. **Standard Library Host Modules (`psychoscript-std`):** `std_host.blood`, `std_seal.blood`, `std_crypto.blood`, `std_zip.blood`.
5. **Runtime, Snapshots & Entry Points:** `runtime.blood`, `snapshot.blood`, `diagnostic.blood`, `host.blood`, `os_abi.blood`, `api.blood`, `abi.blood`, `main.blood`.

## Native Blood API & OS Service Split

- **`api.blood` & `compiled.blood`:** expose the in-process Blood API under `ps.*` (`ps.Value`, `ps.Labels`, `ps.Host`, `ps.Secrets`, `ps.CodeStore`, `ps.Limits`, `ps.RunSpec`, `ps.Script`, `ps.Compiled`, `ps.Outcome`, `ps.run*`, `ps.compile_script`, `ps.compile_module`), with default/no-op layers (`ps.NoHost`, `ps.InternalSecrets`, `ps.NoCodeStore`) and an in-memory code cache (`ps.CodeStoreMem`).
- **`os_abi.blood` (`service ps.OsAbi`):** decouples VM execution and `psychoscript-std` from `extern service PsHostAbi`:
  - `ps.NoOs`: zero OS capabilities (used by `ps.run_pure*`).
  - `ps.StdSysOs`: pure Blood over `std.sys.{Fs, Env, Random, Process, Net, Dns}` (used by `ps.run*`).
  - `ps.DirectOs`: direct POSIX pipe execution over `std.sys.{Fs, Env, Random, Net, Dns, Clock, ProcSys}` (used by `ps.run_direct*`).
  - `ps.CAbiOs`: forwards C-ABI host callbacks and OS leaves through `PsHostAbi` (used by `abi.blood` and `main.blood`).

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

## C11 ABI (`abi.blood` -> `psychoscript_blood.h`)

ABI version is `1` (`ps_abi_version`). Each runtime handle is a `std.hot` shared box around `PsRuntime`, claimed exclusively for the duration of a call. Negative status codes:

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

Eleven internal `ps__inner_*` symbols are also exported solely for the `c/host_trampoline.c` trap-guard wrapper (`PS_GUARD`) and are not part of the public embedder contract. See the generated `psychoscript_blood.h` and `blood/crates/psychoscript-blood/src/ffi.rs` for exact C/Rust signatures.