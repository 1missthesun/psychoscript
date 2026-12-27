#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#define PS_HIDDEN
#else
#define PS_HIDDEN __attribute__((visibility("hidden")))
#endif

// ---------------------------------------------------------------------------
// Host function, namespace, label-hook, fetch-hook, and module-hook trampolines
// ---------------------------------------------------------------------------

typedef int64_t (*ps_host_invoke_t)(
    uint64_t user_data,
    uint64_t call_id,
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *args_ptr, size_t args_len,
    const uint8_t *lent_ptr, size_t lent_len,
    uint32_t lent_elem_kind,
    uint8_t *out_ptr, size_t out_len);

typedef int64_t (*ps_ns_keys_t)(
    uint64_t user_data,
    const uint8_t *path_ptr, size_t path_len,
    uint8_t *out_ptr, size_t out_len);

typedef int64_t (*ps_label_hook_t)(
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len);

PS_HIDDEN
int64_t ps_c_invoke_host(
    uint64_t fp,
    uint64_t user_data,
    uint64_t call_id,
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *args_ptr, size_t args_len,
    const uint8_t *lent_ptr, size_t lent_len,
    uint32_t lent_elem_kind,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return -2;
    return ((ps_host_invoke_t)(uintptr_t)fp)(
        user_data, call_id,
        path_ptr, path_len,
        args_ptr, args_len,
        lent_ptr, lent_len,
        lent_elem_kind,
        out_ptr, out_len);
}

PS_HIDDEN
int64_t ps_c_invoke_ns_keys(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *path_ptr, size_t path_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return -3;
    return ((ps_ns_keys_t)(uintptr_t)fp)(
        user_data,
        path_ptr, path_len,
        out_ptr, out_len);
}

PS_HIDDEN
int64_t ps_c_invoke_label_decide(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return 0;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, json_ptr, json_len, out_ptr, out_len);
}

PS_HIDDEN
int64_t ps_c_invoke_label_derive(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return 0;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, json_ptr, json_len, out_ptr, out_len);
}

PS_HIDDEN
int64_t ps_c_invoke_fetch(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *req_ptr, size_t req_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return -1;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, req_ptr, req_len, out_ptr, out_len);
}

PS_HIDDEN
int64_t ps_c_invoke_module(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *name_ptr, size_t name_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return -3;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, name_ptr, name_len, out_ptr, out_len);
}

// Single-call >64 KiB host reply buffer (thread-local): a C callback with a large answer may call
// ps_host_write_reply(ptr, len) and return its result (-102 = PS_CB_TLS_REPLY) so the VM reads
// the full answer without invoking a non-idempotent callback a second time.
static _Thread_local uint8_t *g_ps_tls_reply = NULL;
static _Thread_local size_t g_ps_tls_reply_len = 0;

PS_HIDDEN
int64_t ps_c_write_reply(const uint8_t *ptr, size_t len) {
    free(g_ps_tls_reply);
    g_ps_tls_reply = NULL;
    g_ps_tls_reply_len = 0;
    if (len > 16777216ULL) return -4; // RangeError cap (16 MiB)
    uint8_t *buf = (uint8_t *)malloc(len > 0 ? len : 1);
    if (!buf) return -2;
    if (len > 0 && ptr) memcpy(buf, ptr, len);
    g_ps_tls_reply = buf;
    g_ps_tls_reply_len = len;
    return -102; // PS_CB_TLS_REPLY
}

PS_HIDDEN
int64_t ps_c_reply_len(void) {
    return (int64_t)g_ps_tls_reply_len;
}

PS_HIDDEN
int64_t ps_c_take_reply(uint8_t *out_ptr, size_t out_len) {
    size_t n = g_ps_tls_reply_len;
    size_t cp = n < out_len ? n : out_len;
    if (cp > 0 && g_ps_tls_reply && out_ptr) {
        memcpy(out_ptr, g_ps_tls_reply, cp);
    }
    free(g_ps_tls_reply);
    g_ps_tls_reply = NULL;
    g_ps_tls_reply_len = 0;
    return (int64_t)cp;
}

// ---------------------------------------------------------------------------
// --cdylib Trap Code Translation (over Blood's built-in @export trap firewall)
// ---------------------------------------------------------------------------
// In `--cdylib` (`RtMode.Library`), Blood 0.0.19+ wraps every `@export` in its own
// `_setjmp` firewall that saves/restores the enclosing jump buffer, unwinds
// owned state, returns the zero sentinel on trap, and publishes the record via
// `blood_cdylib_last_trap()` and `blood_last_trap_msg()`. Weak fallbacks keep
// CLI and `blood test` (`RtMode.Program`) linking cleanly without referencing
// private runtime TLS symbols.

#ifdef _MSC_VER
// COFF/MSVC has no ELF-style weak definitions; /alternatename resolves to the
// fallback only when the real symbol is absent (e.g. `blood test` / CLI).
#define PS_PRAGMA(x) _Pragma(#x)
#define PS_ALTNAME(sym) PS_PRAGMA(comment(linker, "/alternatename:" #sym "=ps_fallback_" #sym))
#define PS_WEAK_DEF(ret, sym, params, body) \
    ret sym params; \
    ret ps_fallback_##sym params; \
    ret ps_fallback_##sym params body \
    PS_ALTNAME(sym)
#else
#define PS_WEAK_DEF(ret, sym, params, body) \
    __attribute__((weak)) ret sym params body
#endif

PS_WEAK_DEF(int32_t, blood_cdylib_last_trap, (void), { return 0; })
PS_WEAK_DEF(const char *, blood_last_trap_msg, (void), { return ""; })

static _Thread_local char g_ps_last_trap[1024];
static _Thread_local size_t g_ps_last_trap_len = 0;

static void ps_record_trap(const char *msg) {
    const char *src = msg ? msg : "";
    const size_t cap = sizeof(g_ps_last_trap) - 1;
    const char *nul = (const char *)memchr(src, '\0', cap);
    size_t n = nul ? (size_t)(nul - src) : cap;
    if (n == 0) {
        static const char fb[] = "trap: Blood runtime trap caught at C-ABI boundary";
        n = sizeof(fb) - 1;
        memcpy(g_ps_last_trap, fb, n);
    } else {
        memcpy(g_ps_last_trap, src, n);
    }
    g_ps_last_trap[n] = '\0';
    g_ps_last_trap_len = n;
}

PS_WEAK_DEF(int64_t, ps__inner_eval, (uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len), { (void)rt; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_compile, (uint64_t rt, const uint8_t *src, size_t src_len), { (void)rt; (void)src; (void)src_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_eval_compiled, (uint64_t rt, uint32_t prog_id, uint8_t *out, size_t out_len), { (void)rt; (void)prog_id; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_eval_resumable, (uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len), { (void)rt; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_resume_call, (uint64_t rt, uint64_t call_id, uint32_t is_err, const uint8_t *ek, size_t ek_len, const uint8_t *vj, size_t vj_len, uint8_t *out, size_t out_len), { (void)rt; (void)call_id; (void)is_err; (void)ek; (void)ek_len; (void)vj; (void)vj_len; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_snapshot_to_bytes, (uint64_t rt, uint8_t *out, size_t out_len), { (void)rt; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int32_t, ps__inner_snapshot_from_bytes, (uint64_t rt, const uint8_t *snap, size_t snap_len), { (void)rt; (void)snap; (void)snap_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_session_start, (uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len), { (void)rt; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_session_call, (uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *aj, size_t aj_len, uint8_t *out, size_t out_len), { (void)rt; (void)nm; (void)nm_len; (void)aj; (void)aj_len; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_session_eval_module, (uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len), { (void)rt; (void)nm; (void)nm_len; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; })
PS_WEAK_DEF(int64_t, ps__inner_trap_self_test, (uint32_t kind), { (void)kind; return -999999; })

#define PS_GUARD(ret_ty, call_expr) do { \
    ret_ty _r = (call_expr); \
    if (_r == 0 && blood_cdylib_last_trap() != 0) { \
        ps_record_trap(blood_last_trap_msg()); \
        return (ret_ty)-6; \
    } \
    return _r; \
} while (0)

#define PS_GUARD_I64(call_expr) PS_GUARD(int64_t, call_expr)

PS_HIDDEN
int64_t ps_c_read_last_trap(uint8_t *out_ptr, size_t out_len) {
    size_t n = g_ps_last_trap_len;
    if (n == 0) return 0;
    size_t cp = n < out_len ? n : out_len;
    if (cp > 0 && out_ptr) memcpy(out_ptr, g_ps_last_trap, cp);
    return (int64_t)n;
}

PS_HIDDEN
int64_t ps_c_guard_eval(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_eval(rt, src, src_len, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_compile(uint64_t rt, const uint8_t *src, size_t src_len) {
    PS_GUARD_I64(ps__inner_compile(rt, src, src_len));
}

PS_HIDDEN
int64_t ps_c_guard_eval_compiled(uint64_t rt, uint32_t prog_id, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_eval_compiled(rt, prog_id, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_eval_resumable(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_eval_resumable(rt, src, src_len, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_resume_call(uint64_t rt, uint64_t call_id, uint32_t is_err, const uint8_t *ek, size_t ek_len, const uint8_t *vj, size_t vj_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_resume_call(rt, call_id, is_err, ek, ek_len, vj, vj_len, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_snapshot_to_bytes(uint64_t rt, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_snapshot_to_bytes(rt, out, out_len));
}

PS_HIDDEN
int32_t ps_c_guard_snapshot_from_bytes(uint64_t rt, const uint8_t *snap, size_t snap_len) {
    PS_GUARD(int32_t, ps__inner_snapshot_from_bytes(rt, snap, snap_len));
}

PS_HIDDEN
int64_t ps_c_guard_session_start(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_session_start(rt, src, src_len, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_session_call(uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *aj, size_t aj_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_session_call(rt, nm, nm_len, aj, aj_len, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_session_eval_module(uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_session_eval_module(rt, nm, nm_len, src, src_len, out, out_len));
}

PS_HIDDEN
int64_t ps_c_guard_trap_self_test(uint32_t kind) {
    PS_GUARD_I64(ps__inner_trap_self_test(kind));
}