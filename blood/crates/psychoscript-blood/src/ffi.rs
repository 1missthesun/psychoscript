//! The C11 ABI of `libpsychoscript_blood`: the 22 `ps_*` entry points and the host callbacks
//! the Blood runtime calls back into, exactly as `blood/psychoscript/src/abi.blood` exports them
//! (see `blood/ARCHITECTURE.md`, Wave 4 Section 4).
//!
//! Every text argument is a UTF-8 pointer and length pair (a Blood `[u8]` lowers to `(const uint8_t
//! *, size_t)`, a `mut` one to `(uint8_t *, size_t)`). A function that writes into an output
//! buffer copies `min(total, out_len)` bytes and answers `total`, so a caller passes a zero-length
//! buffer to learn the size it must supply; a negative answer is one of the `PS_ERR_*` codes.

#![allow(non_camel_case_types)]

/// The ABI version this library implements; a host refuses a different number.
pub const PS_ABI_VERSION: u32 = 1;

/// The handle is 0, or names a runtime this library freed or never made.
pub const PS_ERR_HANDLE: i64 = -1;
/// The handle is in use on another thread.
pub const PS_ERR_BUSY: i64 = -2;
/// An argument was refused: bad limits, invalid UTF-8, an unknown program id, and so on.
pub const PS_ERR_ARG: i64 = -3;
/// The call is not allowed in the runtime's state: no suspended run, no session, no pending call.
pub const PS_ERR_STATE: i64 = -4;
/// An output length would not fit in `i64`.
pub const PS_ERR_OVERFLOW: i64 = -5;
/// A Blood runtime trap was caught at the `--cdylib` C-ABI boundary without killing the host.
pub const PS_ERR_TRAP: i64 = -6;

/// `ps_runtime_set_limits` flag: `max_steps` is set (bit 0).
pub const LIMIT_MAX_STEPS: u32 = 1;
/// `timeout_ms` is set (bit 1).
pub const LIMIT_TIMEOUT_MS: u32 = 2;
/// `max_heap_bytes` is set (bit 2).
pub const LIMIT_MAX_HEAP_BYTES: u32 = 4;
/// `max_value_depth` is set (bit 3).
pub const LIMIT_MAX_VALUE_DEPTH: u32 = 8;
/// `max_output_bytes` is set (bit 4).
pub const LIMIT_MAX_OUTPUT_BYTES: u32 = 16;
/// `max_source_bytes` is set (bit 5).
pub const LIMIT_MAX_SOURCE_BYTES: u32 = 32;
/// `slice_ms` is set (bit 6).
pub const LIMIT_SLICE_MS: u32 = 64;
/// Every bit `ps_runtime_set_limits` knows; any other bit is `PS_ERR_ARG`.
pub const LIMIT_KNOWN: u32 = 127;

/// `ps_runtime_set_limits_ext` flag: `max_objects` is set (bit 0).
pub const EXT_LIMIT_MAX_OBJECTS: u32 = 1;
/// `max_strings` is set (bit 1).
pub const EXT_LIMIT_MAX_STRINGS: u32 = 2;
/// `max_result_bytes` is set (bit 2).
pub const EXT_LIMIT_MAX_RESULT_BYTES: u32 = 4;
/// `max_array_length` is set (bit 3).
pub const EXT_LIMIT_MAX_ARRAY_LENGTH: u32 = 8;
/// Every bit `ps_runtime_set_limits_ext` knows.
pub const EXT_LIMIT_KNOWN: u32 = 15;

/// A host function that runs on the calling thread and returns its value as JSON.
pub const HOST_FLAG_SYNC: u32 = 0;
/// The value the callback answers is wrapped in a fulfilled `Promise`.
pub const HOST_FLAG_ASYNC: u32 = 1;
/// The call may suspend the run (`PS_CB_SUSPEND`), to be answered by `ps_runtime_resume_call`.
pub const HOST_FLAG_DURABLE: u32 = 2;
/// Calling the function twice with the same arguments is safe.
pub const HOST_FLAG_IDEMPOTENT: u32 = 4;
/// The function may be called with `new`.
pub const HOST_FLAG_CONSTRUCTIBLE: u32 = 8;

/// The callback threw a `TypeError`; `out_buf` holds its NUL-terminated message.
pub const PS_CB_ERR_TYPE: i64 = -1;
/// The callback threw the host failure `HostFailure`.
pub const PS_CB_ERR_HOST: i64 = -2;
/// The callback threw the host failure `NotFound`.
pub const PS_CB_ERR_NOT_FOUND: i64 = -3;
/// The callback threw a `RangeError`.
pub const PS_CB_ERR_RANGE: i64 = -4;
/// The callback threw an `Error`.
pub const PS_CB_ERR_GENERIC: i64 = -5;
/// `out_buf` holds `\"<Kind>\\n<Message>\"`: a host failure of the callback's own kind.
pub const PS_CB_ERR_CUSTOM: i64 = -10;
/// The durable call is waiting: the run suspends and the host answers with `ps_runtime_resume_call`.
pub const PS_CB_SUSPEND: i64 = -100;

/// A Uint8Array's element kind.
pub const ELEM_U8: u32 = 0;
pub const ELEM_U16: u32 = 1;
pub const ELEM_U32: u32 = 2;
pub const ELEM_I32: u32 = 3;
pub const ELEM_F32: u32 = 4;
pub const ELEM_F64: u32 = 5;
pub const ELEM_ARRAY_BUFFER: u32 = 6;
pub const ELEM_DATA_VIEW: u32 = 7;
pub const ELEM_I8: u32 = 8;
pub const ELEM_U8C: u32 = 9;
pub const ELEM_I16: u32 = 10;
pub const ELEM_F16: u32 = 11;
pub const ELEM_BIG_I64: u32 = 12;
pub const ELEM_BIG_U64: u32 = 13;

/// The `lent_elem_kind` that means no bytes were lent to a synchronous host call.
pub const HOST_NO_LEND_KIND: u32 = 255;

/// A host function's callback: returns the JSON bytes written, or a `PS_CB_*` code.
///
/// `fp` is the callback's own pointer, as Blood's `@indirect` convention passes it; `user_data` is
/// the value given at registration. `path` is the host function's name, or a namespace call's
/// dotted path relative to the namespace. `args_json` is a JSON array. `lent_bytes` is a typed array
/// the program lent to a synchronous call (its element kind in `lent_elem_kind`); it is valid only
/// for the duration of the callback.
pub type PsHostInvokeFn = unsafe extern "C" fn(
    user_data: u64,
    call_id: u64,
    path_ptr: *const u8,
    path_len: usize,
    args_json_ptr: *const u8,
    args_json_len: usize,
    lent_ptr: *const u8,
    lent_len: usize,
    lent_elem_kind: u32,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64;

/// A namespace's key callback: writes a JSON array of the names under `path`, or returns a code.
pub type PsNsKeysFn = unsafe extern "C" fn(
    user_data: u64,
    path_ptr: *const u8,
    path_len: usize,
    out_ptr: *mut u8,
    out_len: usize,
) -> i64;

/// A namespace's resolve callback. The ABI gives it the call callback's shape.
pub type PsNsResolveFn = PsHostInvokeFn;

unsafe extern "C" {
    /// The ABI version this library implements (1).
    pub fn ps_abi_version() -> u32;

    /// A fresh runtime in a shared box; 0 when the box table could not grow.
    pub fn ps_runtime_new() -> u64;

    /// Frees the runtime behind `rt`; every later call on the handle is `PS_ERR_HANDLE`.
    pub fn ps_runtime_free(rt: u64);

    /// Installs budgets; `flags` says which of them are set ([/`LIMIT_*`]).
    pub fn ps_runtime_set_limits(
        rt: u64,
        flags: u32,
        max_steps: u64,
        timeout_ms: u64,
        max_heap_bytes: u64,
        max_value_depth: u32,
        max_output_bytes: u64,
        max_source_bytes: u64,
        slice_ms: u64,
    ) -> i32;

    /// Installs extended limits (`max_objects`, `max_strings`, `max_result_bytes`, `max_array_length`).
    pub fn ps_runtime_set_limits_ext(
        rt: u64,
        ext_flags: u32,
        max_objects: u64,
        max_strings: u64,
        max_result_bytes: u64,
        max_array_length: u64,
    ) -> i32;

    /// Sets host-facing setting names for limit stop remedies (empty slice = default; never saved in snapshots).
    pub fn ps_runtime_set_limit_names(
        rt: u64,
        max_objects_ptr: *const u8,
        max_objects_len: usize,
        max_strings_ptr: *const u8,
        max_strings_len: usize,
        max_heap_bytes_ptr: *const u8,
        max_heap_bytes_len: usize,
        max_result_bytes_ptr: *const u8,
        max_result_bytes_len: usize,
    ) -> i32;

    /// Sets how host calls translate program functions (0..=3) and promises (0..=1).
    pub fn ps_runtime_set_translate(rt: u64, functions_mode: u32, promises_mode: u32) -> i32;

    /// Registers the host function `name` the next VM installs as a global of that name.
    pub fn ps_runtime_register_host_fn(
        rt: u64,
        name_ptr: *const u8,
        name_len: usize,
        arity: u32,
        flags: u32,
        cb_fn: u64,
        user_data: u64,
    ) -> i32;

    /// Registers the lazy namespace `name`, resolved through the three callbacks.
    pub fn ps_runtime_register_namespace(
        rt: u64,
        name_ptr: *const u8,
        name_len: usize,
        keys_cb: u64,
        resolve_cb: u64,
        call_cb: u64,
        user_data: u64,
    ) -> i32;

    /// Replaces the static bindings (a JSON object) every later VM installs.
    pub fn ps_runtime_set_bindings_json(rt: u64, json_ptr: *const u8, json_len: usize) -> i32;

    /// Runs `source` once and writes its outcome envelope; answers the envelope's length.
    pub fn ps_runtime_eval(
        rt: u64,
        source_ptr: *const u8,
        source_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i64;

    /// Writes the last outcome's envelope again, without running anything.
    pub fn ps_runtime_last_outcome(rt: u64, out_ptr: *mut u8, out_len: usize) -> i64;

    /// Compiles `source`: a program id `>= 0`, or a negative code with the diagnostic in the last
    /// outcome.
    pub fn ps_runtime_compile(rt: u64, source_ptr: *const u8, source_len: usize) -> i64;

    /// Runs compiled program `prog_id` on a fresh VM.
    pub fn ps_runtime_eval_compiled(rt: u64, prog_id: u32, out_ptr: *mut u8, out_len: usize)
    -> i64;

    /// Runs `source`, suspending on a durable host call instead of failing it.
    pub fn ps_runtime_eval_resumable(
        rt: u64,
        source_ptr: *const u8,
        source_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i64;

    /// Writes the unsettled host call as `{\"call_id\":N,\"path\":\"...\",\"args\":[...]}`, or `\"\"`.
    pub fn ps_runtime_pending_call(rt: u64, out_ptr: *mut u8, out_len: usize) -> i64;

    /// Answers the suspended run's call `call_id` and continues it.
    pub fn ps_runtime_resume_call(
        rt: u64,
        call_id: u64,
        is_err: u32,
        err_kind_ptr: *const u8,
        err_kind_len: usize,
        val_json_ptr: *const u8,
        val_json_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i64;

    /// Writes the active run's snapshot bytes (`PSB1` wire format).
    pub fn ps_runtime_snapshot_to_bytes(rt: u64, out_ptr: *mut u8, out_len: usize) -> i64;

    /// Restores a run from snapshot bytes, re-attaching this runtime's host registrations.
    pub fn ps_runtime_snapshot_from_bytes(rt: u64, snap_ptr: *const u8, snap_len: usize) -> i32;

    /// Starts a session from `source` and writes its outcome envelope.
    pub fn ps_session_start(
        rt: u64,
        source_ptr: *const u8,
        source_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i64;

    /// Calls the session export `name` with the JSON array `args_json`.
    pub fn ps_session_call(
        rt: u64,
        name_ptr: *const u8,
        name_len: usize,
        args_json_ptr: *const u8,
        args_json_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i64;

    /// Evaluates module `source` inside the active session.
    pub fn ps_session_eval_module(
        rt: u64,
        name_ptr: *const u8,
        name_len: usize,
        source_ptr: *const u8,
        source_len: usize,
        out_ptr: *mut u8,
        out_len: usize,
    ) -> i64;

    /// The bytes the active run's reachable heap occupies.
    pub fn ps_runtime_heap_bytes(rt: u64) -> u64;

    /// Collects the active run's garbage and answers the measured heap size afterwards.
    pub fn ps_runtime_gc_collect(rt: u64) -> u64;

    /// Enables/disables value labels and installs the control-flow decision callback.
    pub fn ps_runtime_set_label_hook(
        rt: u64,
        enabled: u32,
        decide_cb: u64,
        decide_user_data: u64,
    ) -> i32;

    /// Configures picked label prefixes (JSON array of strings) and installs the derivation callback.
    pub fn ps_runtime_set_derive_hook(
        rt: u64,
        pick_prefixes_json_ptr: *const u8,
        pick_prefixes_json_len: usize,
        derive_cb: u64,
        derive_user_data: u64,
    ) -> i32;

    /// Enables `psychoscript-std` from a JSON configuration object plus an optional fetch hook.
    pub fn ps_runtime_enable_std(
        rt: u64,
        config_json_ptr: *const u8,
        config_json_len: usize,
        fetch_cb: u64,
        fetch_user_data: u64,
    ) -> i32;

    /// Enables or disables opt-in erasable TypeScript stripping (`0` = off, non-zero = on).
    pub fn ps_runtime_set_typescript(rt: u64, enabled: u32) -> i32;

    /// Copies the calling thread's last `--cdylib` trap diagnostic into `out_ptr`.
    pub fn ps_last_trap_error(out_ptr: *mut u8, out_len: usize) -> i64;

    /// Synthetic trap-isolation self-test (`0` succeeds, `1` triggers a caught Blood bounds trap).
    pub fn ps_runtime_trap_self_test(kind: u32) -> i64;
}
