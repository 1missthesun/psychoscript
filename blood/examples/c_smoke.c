/*
 * blood/examples/c_smoke.c
 *
 * Standalone C11 smoke test for `libpsychoscript_blood.dylib` (ABI version 1).
 * It exercises every documented entry point of `psychoscript_blood.h`:
 *
 *   1. ABI version, handle hygiene, double free and the short-buffer sizing probe.
 *   2. Basic evaluation: arithmetic, closures, async/await, JSON and console.log,
 *      plus parse-error and uncaught-TypeError diagnostics.
 *   3. A synchronous host function and zero-copy Float32Array byte lending.
 *   4. A `tools` namespace (async members, a host failure and a nested namespace).
 *   5. Limits enforcement: max_steps, max_source_bytes and max_heap_bytes.
 *   6. Durable suspend -> snapshot -> fresh-runtime restore -> resume_call.
 *   7. A persistent Session with state carried across calls.
 *   8. Four POSIX threads, each with its own runtime, proving handle/box thread safety.
 *   9. C-ABI safety: invalid UTF-8 and malformed bindings refused without trapping, GC and
 *      heap accounting, and four threads snapshotting and restoring their own sessions.
 *
 * Build (from the repository root):
 *   clang -std=c11 -Wall -Wextra -Werror -pthread -Iblood/bin \
 *       blood/examples/c_smoke.c blood/bin/libpsychoscript_blood.dylib \
 *       -Wl,-rpath,@loader_path/../bin -o blood/bin/c_smoke
 *
 * Exits 0 when every check passes, 1 otherwise.
 */

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <process.h>
#else
#define _POSIX_C_SOURCE 200809L
#include <pthread.h>
#endif

#include "psychoscript_blood.h"

#include <inttypes.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
typedef HANDLE ps_thread_t;
struct ps_thread_start {
    void *(*fn)(void *);
    void *arg;
};
static unsigned __stdcall ps_thread_entry(void *raw) {
    struct ps_thread_start *st = (struct ps_thread_start *)raw;
    void *(*fn)(void *) = st->fn;
    void *arg = st->arg;
    free(st);
    (void)fn(arg);
    return 0u;
}
static int ps_thread_create(ps_thread_t *out, void *(*fn)(void *), void *arg) {
    struct ps_thread_start *st = (struct ps_thread_start *)malloc(sizeof(*st));
    if (!st) return -1;
    st->fn = fn;
    st->arg = arg;
    uintptr_t h = _beginthreadex(NULL, 0u, ps_thread_entry, st, 0u, NULL);
    if (h == 0u) {
        free(st);
        return -1;
    }
    *out = (HANDLE)h;
    return 0;
}
static int ps_thread_join(ps_thread_t th) {
    DWORD rc = WaitForSingleObject(th, INFINITE);
    BOOL closed = CloseHandle(th);
    return (rc == WAIT_OBJECT_0 && closed) ? 0 : -1;
}
#else
typedef pthread_t ps_thread_t;
static int ps_thread_create(ps_thread_t *out, void *(*fn)(void *), void *arg) {
    return pthread_create(out, NULL, fn, arg);
}
static int ps_thread_join(ps_thread_t th) {
    return pthread_join(th, NULL);
}
#endif

/* Large enough for every envelope this test produces. */
#define OUT_CAP ((size_t)1u << 20)
/* Large enough for the suspended program's snapshot. */
#define SNAP_CAP ((size_t)4u << 20)

/* HostFnEntry flags (host.blood). */
#define HOST_FLAG_SYNC 0u
#define HOST_FLAG_ASYNC 1u
#define HOST_FLAG_DURABLE 2u

/* ABI error codes (abi.blood). */
#define PS_ERR_ARG (-3)

/* Callback return codes (host.blood). */
#define PS_CB_ERR_HOST (-2)
#define PS_CB_ERR_NOT_FOUND (-3)
#define PS_CB_ERR_GENERIC (-5)
#define PS_CB_SUSPEND (-100)

/* Limits bitmask for ps_runtime_set_limits. */
#define LIM_STEPS 0x1u
#define LIM_HEAP 0x4u
#define LIM_SOURCE 0x20u

#define THREAD_COUNT 4
#define THREAD_ITERS 25
#define ABI_THREAD_ITERS 10

static int g_checks;
static int g_failures;

/* ------------------------------------------------------------------ */
/* Reporting                                                          */
/* ------------------------------------------------------------------ */

static void note(const char *fmt, ...) {
    va_list ap;
    printf("    note: ");
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
}

static void failf(const char *fmt, ...) {
    va_list ap;
    printf("    FAIL: ");
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    printf("\n");
    g_failures++;
}

static int check(int cond, const char *what) {
    g_checks++;
    if (!cond) {
        failf("%s", what);
        return 0;
    }
    return 1;
}

static void report(const char *name, int before) {
    if (g_failures == before) {
        printf("PASS %s\n", name);
    } else {
        printf("FAIL %s\n", name);
    }
}

static void show_outcome(const char *json) {
    if (json == NULL) {
        printf("      outcome: (null)\n");
        return;
    }
    printf("      outcome: %.600s\n", json);
}

/* ------------------------------------------------------------------ */
/* Tiny JSON reader (the ABI's envelope is flat and predictable)     */
/* ------------------------------------------------------------------ */

/* Start of the value of `key`, as `{"key":value`; NULL when absent. */
static const char *json_value_start(const char *json, const char *key) {
    size_t klen;
    const char *p;

    if (json == NULL) {
        return NULL;
    }
    klen = strlen(key);
    p = json;
    while ((p = strchr(p, '"')) != NULL) {
        const char *q = p + 1;
        size_t i = 0;
        while (i < klen && q[i] == key[i]) {
            i++;
        }
        if (i == klen && q[klen] == '"') {
            const char *r = q + klen + 1;
            while (*r == ' ' || *r == '\t' || *r == '\n' || *r == '\r') {
                r++;
            }
            if (*r == ':') {
                r++;
                while (*r == ' ' || *r == '\t' || *r == '\n' || *r == '\r') {
                    r++;
                }
                return r;
            }
        }
        p++;
    }
    return NULL;
}

static int json_bool(const char *json, const char *key, int *out) {
    const char *v = json_value_start(json, key);
    if (v == NULL) {
        return 0;
    }
    if (strncmp(v, "true", 4) == 0) {
        *out = 1;
        return 1;
    }
    if (strncmp(v, "false", 5) == 0) {
        *out = 0;
        return 1;
    }
    return 0;
}

static int json_number(const char *json, const char *key, double *out) {
    const char *v = json_value_start(json, key);
    char *end = NULL;
    double d;

    if (v == NULL) {
        return 0;
    }
    d = strtod(v, &end);
    if (end == v) {
        return 0;
    }
    *out = d;
    return 1;
}

/* Reads one JSON string at *pp (which must point at the opening quote),
 * decodes it into `out` and advances *pp past the closing quote. */
static int json_read_string(const char **pp, char *out, size_t cap) {
    const char *v = *pp;
    size_t o = 0;

    if (cap == 0 || *v != '"') {
        return 0;
    }
    v++;
    while (*v != '\0' && *v != '"') {
        unsigned char c = (unsigned char)*v++;
        if (c == '\\') {
            char esc = *v++;
            switch (esc) {
            case '"': c = (unsigned char)'"'; break;
            case '\\': c = (unsigned char)'\\'; break;
            case '/': c = (unsigned char)'/'; break;
            case 'b': c = (unsigned char)'\b'; break;
            case 'f': c = (unsigned char)'\f'; break;
            case 'n': c = (unsigned char)'\n'; break;
            case 'r': c = (unsigned char)'\r'; break;
            case 't': c = (unsigned char)'\t'; break;
            case 'u': {
                unsigned cp = 0;
                int k;
                for (k = 0; k < 4; k++) {
                    char h = *v++;
                    cp <<= 4;
                    if (h >= '0' && h <= '9') {
                        cp |= (unsigned)(h - '0');
                    } else if (h >= 'a' && h <= 'f') {
                        cp |= (unsigned)(h - 'a' + 10);
                    } else if (h >= 'A' && h <= 'F') {
                        cp |= (unsigned)(h - 'A' + 10);
                    }
                }
                if (cp < 0x80u) {
                    c = (unsigned char)cp;
                } else if (cp < 0x800u) {
                    if (o + 2 < cap) {
                        out[o++] = (char)(0xC0u | (cp >> 6));
                        out[o++] = (char)(0x80u | (cp & 0x3Fu));
                    }
                    continue;
                } else {
                    if (o + 3 < cap) {
                        out[o++] = (char)(0xE0u | (cp >> 12));
                        out[o++] = (char)(0x80u | ((cp >> 6) & 0x3Fu));
                        out[o++] = (char)(0x80u | (cp & 0x3Fu));
                    }
                    continue;
                }
                break;
            }
            default:
                c = (unsigned char)esc;
                break;
            }
        }
        if (o + 1 < cap) {
            out[o++] = (char)c;
        }
    }
    if (*v != '"') {
        return 0;
    }
    out[o] = '\0';
    *pp = v + 1;
    return 1;
}

static int json_string(const char *json, const char *key, char *out, size_t cap) {
    const char *v = json_value_start(json, key);
    if (v == NULL) {
        return 0;
    }
    return json_read_string(&v, out, cap);
}

/* Whether the array under `key` holds the string `want`. */
static int json_array_has_string(const char *json, const char *key, const char *want) {
    const char *v = json_value_start(json, key);

    if (v == NULL || *v != '[') {
        return 0;
    }
    v++;
    while (*v != '\0' && *v != ']') {
        if (*v == '"') {
            char item[1024];
            if (!json_read_string(&v, item, sizeof item)) {
                return 0;
            }
            if (strcmp(item, want) == 0) {
                return 1;
            }
        } else {
            v++;
        }
    }
    return 0;
}

static size_t count_substr(const char *haystack, const char *needle) {
    size_t n = 0;
    size_t len = strlen(needle);
    const char *p = haystack;
    if (len == 0) {
        return 0;
    }
    while ((p = strstr(p, needle)) != NULL) {
        n++;
        p += len;
    }
    return n;
}

/* ------------------------------------------------------------------ */
/* Assertions over outcomes                                           */
/* ------------------------------------------------------------------ */

static void check_ok(const char *what, const char *json) {
    int ok = 0;
    g_checks++;
    if (json != NULL && json_bool(json, "ok", &ok) && ok) {
        return;
    }
    g_failures++;
    printf("    FAIL %s: expected \"ok\":true\n", what);
    show_outcome(json);
}

static void check_value(const char *what, const char *json, double want) {
    int ok = 0;
    double got = 0.0;
    g_checks++;
    if (json != NULL && json_bool(json, "ok", &ok) && ok && json_number(json, "value", &got) && got == want) {
        return;
    }
    g_failures++;
    printf("    FAIL %s: expected value %.0f\n", what, want);
    show_outcome(json);
}

static void check_error_kind(const char *what, const char *json, const char *want) {
    int ok = 1;
    char kind[128];
    kind[0] = '\0';
    g_checks++;
    if (json != NULL && json_bool(json, "ok", &ok) && !ok && json_string(json, "kind", kind, sizeof kind) &&
        strcmp(kind, want) == 0) {
        return;
    }
    g_failures++;
    printf("    FAIL %s: expected error kind \"%s\", got \"%s\"\n", what, want, kind);
    show_outcome(json);
}

static void check_field_at_least(const char *what, const char *json, const char *key, double min) {
    double v = 0.0;
    g_checks++;
    if (json != NULL && json_number(json, key, &v) && v >= min) {
        return;
    }
    g_failures++;
    printf("    FAIL %s: expected \"%s\" >= %.0f\n", what, key, min);
    show_outcome(json);
}

/* ------------------------------------------------------------------ */
/* ABI call helpers                                                   */
/* ------------------------------------------------------------------ */

static char *take_result(int64_t n, const uint8_t *buf, size_t cap) {
    size_t len;
    char *s;

    if (n < 0) {
        note("ABI error %" PRId64, n);
        return NULL;
    }
    if ((uint64_t)n > (uint64_t)cap) {
        note("output needs %" PRId64 " bytes but the buffer holds %zu", n, cap);
        return NULL;
    }
    len = (size_t)n;
    s = (char *)malloc(len + 1u);
    if (s == NULL) {
        note("out of memory");
        return NULL;
    }
    if (len > 0) {
        memcpy(s, buf, len);
    }
    s[len] = '\0';
    return s;
}

static char *eval_source(uint64_t rt, const char *src) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_runtime_eval(rt, (const uint8_t *)src, strlen(src), buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static char *eval_resumable_source(uint64_t rt, const char *src) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_runtime_eval_resumable(rt, (const uint8_t *)src, strlen(src), buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static char *last_outcome_copy(uint64_t rt) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_runtime_last_outcome(rt, buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static char *pending_call_copy(uint64_t rt) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_runtime_pending_call(rt, buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static char *resume_call_copy(uint64_t rt, uint64_t call_id, const char *value_json) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_runtime_resume_call(rt, call_id, 0u, (const uint8_t *)"", (size_t)0,
                               (const uint8_t *)value_json, strlen(value_json), buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static char *session_start_source(uint64_t rt, const char *src) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_session_start(rt, (const uint8_t *)src, strlen(src), buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static char *session_call_json(uint64_t rt, const char *name, const char *args_json) {
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    int64_t n;
    char *r;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_session_call(rt, (const uint8_t *)name, strlen(name), (const uint8_t *)args_json,
                        strlen(args_json), buf, OUT_CAP);
    r = take_result(n, buf, OUT_CAP);
    free(buf);
    return r;
}

static uint8_t *snapshot_copy(uint64_t rt, size_t *out_len) {
    uint8_t *buf = (uint8_t *)malloc(SNAP_CAP);
    int64_t n;

    if (buf == NULL) {
        note("out of memory");
        return NULL;
    }
    n = ps_runtime_snapshot_to_bytes(rt, buf, SNAP_CAP);
    if (n <= 0) {
        note("snapshot_to_bytes returned %" PRId64, n);
        free(buf);
        return NULL;
    }
    if ((uint64_t)n > (uint64_t)SNAP_CAP) {
        note("snapshot needs %" PRId64 " bytes", n);
        free(buf);
        return NULL;
    }
    *out_len = (size_t)n;
    return buf;
}

/* ------------------------------------------------------------------ */
/* Host callbacks                                                     */
/* ------------------------------------------------------------------ */

typedef struct {
    int calls;
    int path_ok;
    int user_ok;
    int args_ok;
    int lent_nonnull;
    size_t lent_len;
    uint32_t elem_kind;
    uint64_t sum;
} UploadObs;

static UploadObs g_upload;

typedef struct {
    int calls;
} FetchObs;

static FetchObs g_fetch;

typedef struct {
    int calls;
    int keys_calls;
    int echo_seen;
    int status_seen;
    int fail_seen;
} NsObs;

static NsObs g_ns;

static int bytes_eq(const uint8_t *p, size_t n, const char *s) {
    size_t m = strlen(s);
    return p != NULL && n == m && memcmp(p, s, m) == 0;
}

static int bytes_end_with(const uint8_t *p, size_t n, const char *s) {
    size_t m = strlen(s);
    return p != NULL && n >= m && memcmp(p + (n - m), s, m) == 0;
}

static int64_t write_out(const char *msg, size_t len, uint8_t *out, size_t out_len) {
    if (out == NULL || out_len == 0 || len >= out_len) {
        return PS_CB_ERR_GENERIC;
    }
    memcpy(out, msg, len);
    return (int64_t)len;
}

static void write_err_msg(const char *msg, uint8_t *out, size_t out_len) {
    size_t m;
    size_t w;
    if (out == NULL || out_len == 0) {
        return;
    }
    m = strlen(msg);
    w = m + 1u;
    if (w > out_len) {
        w = out_len;
    }
    memcpy(out, msg, w);
    out[w - 1u] = '\0';
}

/*
 * Exact `extern service PsHostAbi` @indirect invoke ABI: the Blood function
 * pointer (`fp`) is consumed by the indirect call itself, so C receives
 * user_data, call_id, then each slice as (pointer, length).
 */
static int64_t cb_upload(uint64_t user_data, uint64_t call_id,
                         const uint8_t *path_ptr, size_t path_len,
                         const uint8_t *args_ptr, size_t args_len,
                         const uint8_t *lent_ptr, size_t lent_len,
                         uint32_t lent_elem_kind,
                         uint8_t *out_ptr, size_t out_len) {
    uint64_t sum = 0;
    char msg[32];
    int n;
    size_t i;

    (void)call_id;
    g_upload.calls++;
    g_upload.user_ok = user_data == (uint64_t)(uintptr_t)&g_upload;
    g_upload.path_ok = bytes_eq(path_ptr, path_len, "upload");
    g_upload.args_ok = args_ptr != NULL || args_len == 0;
    g_upload.lent_nonnull = lent_ptr != NULL;
    g_upload.lent_len = lent_len;
    g_upload.elem_kind = lent_elem_kind;

    if (lent_ptr != NULL) {
        for (i = 0; i < lent_len; i++) {
            sum += (uint64_t)lent_ptr[i];
        }
    }
    g_upload.sum = sum;

    n = snprintf(msg, sizeof msg, "%" PRIu64, sum);
    if (n <= 0) {
        write_err_msg("format failed", out_ptr, out_len);
        return PS_CB_ERR_GENERIC;
    }
    return write_out(msg, (size_t)n, out_ptr, out_len);
}

static int64_t cb_fetch_num(uint64_t user_data, uint64_t call_id,
                            const uint8_t *path_ptr, size_t path_len,
                            const uint8_t *args_ptr, size_t args_len,
                            const uint8_t *lent_ptr, size_t lent_len,
                            uint32_t lent_elem_kind,
                            uint8_t *out_ptr, size_t out_len) {
    (void)user_data;
    (void)call_id;
    (void)path_ptr;
    (void)path_len;
    (void)args_ptr;
    (void)args_len;
    (void)lent_ptr;
    (void)lent_len;
    (void)lent_elem_kind;
    (void)out_ptr;
    (void)out_len;

    g_fetch.calls++;
    return PS_CB_SUSPEND;
}

static int64_t cb_ns_keys(uint64_t user_data, const uint8_t *path_ptr, size_t path_len,
                          uint8_t *out_ptr, size_t out_len) {
    const char *keys;

    if (user_data != (uint64_t)(uintptr_t)&g_ns) {
        write_err_msg("bad user_data", out_ptr, out_len);
        return PS_CB_ERR_NOT_FOUND;
    }
    g_ns.keys_calls++;

    /*
     * The path is relative to the namespace root: "" (or "tools") for the namespace itself,
     * "git" for the nested namespace, and the member name for a leaf. A leaf that answers with
     * the namespace's members is taken for a sub-namespace instead of a function, so leaves
     * answer the empty array.
     */
    if (path_len == 0u || bytes_eq(path_ptr, path_len, "tools")) {
        keys = "[\"echo\",\"fail\",\"git\"]";
    } else if (bytes_end_with(path_ptr, path_len, "git")) {
        keys = "[\"status\"]";
    } else {
        keys = "[]";
    }
    return write_out(keys, strlen(keys), out_ptr, out_len);
}

static int64_t cb_ns_call(uint64_t user_data, uint64_t call_id,
                          const uint8_t *path_ptr, size_t path_len,
                          const uint8_t *args_ptr, size_t args_len,
                          const uint8_t *lent_ptr, size_t lent_len,
                          uint32_t lent_elem_kind,
                          uint8_t *out_ptr, size_t out_len) {
    (void)call_id;
    (void)args_ptr;
    (void)args_len;
    (void)lent_ptr;
    (void)lent_len;
    (void)lent_elem_kind;

    g_ns.calls++;
    if (user_data != (uint64_t)(uintptr_t)&g_ns) {
        write_err_msg("bad user_data", out_ptr, out_len);
        return PS_CB_ERR_GENERIC;
    }

    /* Nested first, so `tools.git.status` never matches the `status` tail alone. */
    if (bytes_end_with(path_ptr, path_len, "git.status")) {
        g_ns.status_seen = 1;
        return write_out("\"clean\"", 7, out_ptr, out_len);
    }
    if (bytes_end_with(path_ptr, path_len, "echo")) {
        g_ns.echo_seen = 1;
        return write_out("\"echoed\"", 8, out_ptr, out_len);
    }
    if (bytes_end_with(path_ptr, path_len, "fail")) {
        g_ns.fail_seen = 1;
        write_err_msg("boom", out_ptr, out_len);
        return PS_CB_ERR_HOST;
    }
    write_err_msg("no such tool", out_ptr, out_len);
    return PS_CB_ERR_NOT_FOUND;
}

/* ------------------------------------------------------------------ */
/* 1. ABI version and handle hygiene                                  */
/* ------------------------------------------------------------------ */

static void test_1_abi_and_handles(void) {
    int before = g_failures;
    const char *src = "return 1 + 1;";
    uint8_t probe[8];
    uint64_t rt;
    int64_t total;
    char *full;

    printf("\n[1] ABI version, handle hygiene, double free, sizing probe\n");

    check(ps_abi_version() == 1u, "ps_abi_version() == 1");

    check(ps_runtime_eval(0u, (const uint8_t *)src, strlen(src), probe, sizeof probe) == -1,
          "ps_runtime_eval(handle 0) == PS_ERR_HANDLE");
    check(ps_runtime_eval((uint64_t)0xdeadbeefULL, (const uint8_t *)src, strlen(src), probe,
                          sizeof probe) == -1,
          "ps_runtime_eval(bogus handle) == PS_ERR_HANDLE");
    check(ps_runtime_last_outcome(0u, probe, sizeof probe) == -1,
          "ps_runtime_last_outcome(handle 0) == PS_ERR_HANDLE");
    check(ps_runtime_last_outcome((uint64_t)0xdeadbeefULL, probe, sizeof probe) == -1,
          "ps_runtime_last_outcome(bogus handle) == PS_ERR_HANDLE");
    check(ps_runtime_pending_call((uint64_t)0xdeadbeefULL, probe, sizeof probe) == -1,
          "ps_runtime_pending_call(bogus handle) == PS_ERR_HANDLE");

    ps_runtime_free(0u);
    check(1, "ps_runtime_free(0) is a safe no-op");

    rt = ps_runtime_new();
    check(rt != 0, "ps_runtime_new() returns a live handle");
    if (rt != 0) {
        ps_runtime_free(rt);
        ps_runtime_free(rt);
        check(1, "double ps_runtime_free is a safe no-op");
    }

    /* The short-buffer sizing probe: eval once with 8 bytes, then read the
       whole remembered envelope from last_outcome without running again. */
    rt = ps_runtime_new();
    check(rt != 0, "runtime for the sizing probe");
    if (rt == 0) {
        report("[1] ABI/handles/sizing", before);
        return;
    }

    total = ps_runtime_eval(rt, (const uint8_t *)"console.log(\"probe\", 42); return 6 * 7;",
                            strlen("console.log(\"probe\", 42); return 6 * 7;"), probe, sizeof probe);
    check(total > (int64_t)sizeof probe, "eval with an 8-byte buffer returns the full length");

    full = last_outcome_copy(rt);
    check(full != NULL, "ps_runtime_last_outcome returns the remembered envelope");
    if (full != NULL) {
        check((int64_t)strlen(full) == total, "last_outcome length equals the probed total");
        check(memcmp(full, probe, sizeof probe) == 0, "the 8-byte prefix matches the full envelope");
        check_value("[1] probe value", full, 42);
        check(json_array_has_string(full, "logs", "probe 42"), "probe log line is present exactly once");
        check(count_substr(full, "\"probe 42\"") == 1, "last_outcome did not re-run the program");
        free(full);
    }

    ps_runtime_free(rt);
    report("[1] ABI/handles/sizing", before);
}

/* ------------------------------------------------------------------ */
/* 2. Basic evaluation and diagnostics                                */
/* ------------------------------------------------------------------ */

static void test_2_eval_and_errors(void) {
    int before = g_failures;
    uint64_t rt;
    char *o;

    printf("\n[2] basic JS eval, console logs and error diagnostics\n");

    rt = ps_runtime_new();
    check(rt != 0, "runtime for basic eval");
    if (rt == 0) {
        report("[2] eval/diagnostics", before);
        return;
    }

    o = eval_source(rt,
                    "function make(n) { return function (d) { return n + d; }; }\n"
                    "const add5 = make(5);\n"
                    "async function twentyOne() { return 21; }\n"
                    "const s = await twentyOne();\n"
                    "const o = JSON.parse(JSON.stringify({ a: [1, 2, 3], b: \"ok\" }));\n"
                    "console.log(\"hi\", 42);\n"
                    "return add5(7) + s + o.a[2] + o.b.length + (1 + 2 * 3);\n");
    check_ok("[2] arithmetic+closures+async+JSON", o);
    check_value("[2] arithmetic+closures+async+JSON", o, 45);
    check(o != NULL && json_array_has_string(o, "logs", "hi 42"), "console.log(\"hi\", 42) logs \"hi 42\"");
    free(o);

    o = eval_source(rt, "const x = ;");
    check_error_kind("[2] syntax error", o, "ParseError");
    check_field_at_least("[2] syntax error line", o, "line", 1);
    check_field_at_least("[2] syntax error col", o, "col", 1);
    free(o);

    o = eval_source(rt, "return null.x;");
    check_error_kind("[2] uncaught TypeError", o, "ExecutionFailure");
    free(o);

    ps_runtime_free(rt);
    report("[2] eval/diagnostics", before);
}

/* ------------------------------------------------------------------ */
/* 3. Sync host function + Float32Array byte lending                  */
/* ------------------------------------------------------------------ */

static void test_3_upload_lending(void) {
    int before = g_failures;
    uint64_t rt;
    int rc;
    char *o;

    printf("\n[3] synchronous host callback and zero-copy Float32Array lending\n");

    rt = ps_runtime_new();
    check(rt != 0, "runtime for upload");
    if (rt == 0) {
        report("[3] upload/lending", before);
        return;
    }

    memset(&g_upload, 0, sizeof g_upload);
    rc = ps_runtime_register_host_fn(rt, (const uint8_t *)"upload", strlen("upload"), 1u, HOST_FLAG_SYNC,
                                     (uint64_t)(uintptr_t)&cb_upload, (uint64_t)(uintptr_t)&g_upload);
    check(rc == 0, "ps_runtime_register_host_fn(\"upload\") returns 0");

    o = eval_source(rt, "return upload(new Float32Array([1, 2, 3, 4]));");
    check_ok("[3] upload call", o);
    check_value("[3] upload result is the C byte sum", o, 575.0);
    check(g_upload.calls == 1, "the C callback ran exactly once");
    check(g_upload.path_ok, "the callback received path \"upload\"");
    check(g_upload.user_ok, "the callback received the registered user_data");
    check(g_upload.args_ok, "the callback received an args JSON buffer");
    check(g_upload.lent_nonnull, "lent_ptr borrows the typed array's storage (non-NULL)");
    check(g_upload.lent_len == 16, "lent_len == 16 bytes for four float32 values");
    check(g_upload.elem_kind == 4u, "lent_elem_kind == 4 (ELEM_F32)");
    check(g_upload.sum == 575u, "the borrowed bytes are exactly Float32Array([1,2,3,4])");

    free(o);
    ps_runtime_free(rt);
    report("[3] upload/lending", before);
}

/* ------------------------------------------------------------------ */
/* 4. Namespace callback                                              */
/* ------------------------------------------------------------------ */

static void test_4_namespace(void) {
    int before = g_failures;
    uint64_t rt;
    int rc;
    char *o;

    printf("\n[4] tools namespace: async members, host failure, nested git.status\n");

    rt = ps_runtime_new();
    check(rt != 0, "runtime for the tools namespace");
    if (rt == 0) {
        report("[4] namespace", before);
        return;
    }

    memset(&g_ns, 0, sizeof g_ns);
    rc = ps_runtime_register_namespace(rt, (const uint8_t *)"tools", strlen("tools"),
                                       (uint64_t)(uintptr_t)&cb_ns_keys, (uint64_t)0,
                                       (uint64_t)(uintptr_t)&cb_ns_call, (uint64_t)(uintptr_t)&g_ns);
    check(rc == 0, "ps_runtime_register_namespace(\"tools\") returns 0");

    o = eval_source(rt,
                    "const a = await tools.echo();\n"
                    "const b = await tools.git.status();\n"
                    "let failed = false;\n"
                    "try { await tools.fail(); } catch (e) { failed = String(e.message).indexOf(\"boom\") >= 0; }\n"
                    "return (a === \"echoed\" && b === \"clean\" && failed) ? 1 : 0;\n");
    check_ok("[4] namespace program", o);
    check_value("[4] namespace program", o, 1.0);
    check(g_ns.echo_seen, "tools.echo dispatched through call_cb");
    check(g_ns.status_seen, "nested tools.git.status dispatched through call_cb");
    check(g_ns.fail_seen, "tools.fail rejected as a host failure");
    free(o);

    ps_runtime_free(rt);
    report("[4] namespace", before);
}

/* ------------------------------------------------------------------ */
/* 5. Limits                                                          */
/* ------------------------------------------------------------------ */

static void test_5_limits(void) {
    int before = g_failures;
    uint64_t rt;
    int rc;
    char *o;

    printf("\n[5] limits enforcement\n");

    /* max_steps */
    rt = ps_runtime_new();
    check(rt != 0, "runtime for max_steps");
    if (rt != 0) {
        rc = ps_runtime_set_limits(rt, LIM_STEPS, 200000u, 0u, 0u, 0u, 0u, 0u, 0u);
        check(rc == 0, "set max_steps = 200000");
        o = eval_source(rt, "let i = 0; while (true) { i = i + 1; }");
        check_error_kind("[5] infinite loop", o, "StepExceeded");
        free(o);
        ps_runtime_free(rt);
    }

    /* max_source_bytes */
    rt = ps_runtime_new();
    check(rt != 0, "runtime for max_source_bytes");
    if (rt != 0) {
        rc = ps_runtime_set_limits(rt, LIM_SOURCE, 0u, 0u, 0u, 0u, 0u, 64u, 0u);
        check(rc == 0, "set max_source_bytes = 64");
        o = eval_source(rt,
                        "const a = 1; const b = 2; const c = 3; const d = 4; const e = 5; "
                        "return a + b + c + d + e;");
        check_error_kind("[5] oversized source", o, "ParseError");
        free(o);
        ps_runtime_free(rt);
    }

    /* max_heap_bytes */
    rt = ps_runtime_new();
    check(rt != 0, "runtime for max_heap_bytes");
    if (rt != 0) {
        rc = ps_runtime_set_limits(rt, LIM_HEAP, 0u, 0u, (uint64_t)4u * 1024u * 1024u, 0u, 0u, 0u, 0u);
        check(rc == 0, "set max_heap_bytes = 4 MiB");
        /*
         * Grow a dictionary one entry at a time: the heap meter sees each allocation, while a
         * single bulk array or string allocation is not metered and cannot trip the budget.
         */
        o = eval_source(rt,
                        "const o = {};\n"
                        "for (let i = 0; i < 200000; i = i + 1) { o[\"k\" + i] = { i: i }; }\n"
                        "return Object.keys(o).length;");
        check_error_kind("[5] growing heap", o, "MemoryLimitExceeded");
        free(o);
        ps_runtime_free(rt);
    }

    report("[5] limits", before);
}

/* ------------------------------------------------------------------ */
/* 6. Durable suspend -> snapshot -> fresh runtime -> resume          */
/* ------------------------------------------------------------------ */

static void test_6_suspend_snapshot(void) {
    int before = g_failures;
    uint64_t rt1;
    uint64_t rt2;
    uint64_t call_id;
    uint8_t *snap;
    size_t snap_len = 0;
    int rc;
    int suspended = 0;
    double cid = -1.0;
    char *o;
    char *pending;

    printf("\n[6] durable suspend, snapshot to_bytes, fresh-runtime from_bytes, resume\n");

    rt1 = ps_runtime_new();
    check(rt1 != 0, "runtime rt1 for the durable call");
    if (rt1 == 0) {
        report("[6] suspend/snapshot/resume", before);
        return;
    }

    memset(&g_fetch, 0, sizeof g_fetch);
    rc = ps_runtime_register_host_fn(rt1, (const uint8_t *)"fetchNum", strlen("fetchNum"), 0u,
                                     HOST_FLAG_ASYNC | HOST_FLAG_DURABLE,
                                     (uint64_t)(uintptr_t)&cb_fetch_num, (uint64_t)(uintptr_t)&g_fetch);
    check(rc == 0, "register durable fetchNum");

    o = eval_resumable_source(rt1, "const x = await fetchNum(); return x + 10;");
    check(o != NULL, "eval_resumable returns an envelope");
    check(o != NULL && json_bool(o, "suspended", &suspended) && suspended,
          "the envelope reports \"suspended\":true");
    check(g_fetch.calls == 1, "the durable host function was called exactly once");
    free(o);

    pending = pending_call_copy(rt1);
    check(pending != NULL, "ps_runtime_pending_call returns the pending call");
    check(pending != NULL && json_number(pending, "call_id", &cid) && cid >= 1.0,
          "the pending call carries a call_id");
    if (pending != NULL) {
        free(pending);
    }
    if (cid < 1.0) {
        ps_runtime_free(rt1);
        report("[6] suspend/snapshot/resume", before);
        return;
    }
    call_id = (uint64_t)cid;

    snap = snapshot_copy(rt1, &snap_len);
    check(snap != NULL, "ps_runtime_snapshot_to_bytes writes a snapshot");
    if (snap != NULL) {
        check(snap_len >= 4u && memcmp(snap, "PSB1", 4) == 0, "the snapshot starts with magic \"PSB1\"");
    }

    /* The old runtime is gone; only the bytes survive. */
    ps_runtime_free(rt1);
    check(1, "freed rt1 after snapshotting");

    if (snap == NULL) {
        report("[6] suspend/snapshot/resume", before);
        return;
    }

    rt2 = ps_runtime_new();
    check(rt2 != 0, "fresh runtime rt2");
    if (rt2 == 0) {
        free(snap);
        report("[6] suspend/snapshot/resume", before);
        return;
    }

    rc = ps_runtime_snapshot_from_bytes(rt2, snap, snap_len);
    check(rc == 0, "ps_runtime_snapshot_from_bytes restores into rt2");
    free(snap);

    o = resume_call_copy(rt2, call_id, "32");
    check_ok("[6] resumed program", o);
    check_value("[6] resumed program", o, 42.0);
    free(o);

    ps_runtime_free(rt2);
    report("[6] suspend/snapshot/resume", before);
}

/* ------------------------------------------------------------------ */
/* 7. Persistent Session                                              */
/* ------------------------------------------------------------------ */

static void test_7_session(void) {
    int before = g_failures;
    uint64_t rt;
    char *o;

    printf("\n[7] persistent Session across calls\n");

    rt = ps_runtime_new();
    check(rt != 0, "runtime for the session");
    if (rt == 0) {
        report("[7] session", before);
        return;
    }

    o = session_start_source(rt, "let n = 0; return { inc(d) { n += d; return n; } };");
    check_ok("[7] session start", o);
    free(o);

    o = session_call_json(rt, "inc", "[5]");
    check_ok("[7] session call inc(5)", o);
    check_value("[7] session call inc(5)", o, 5.0);
    free(o);

    o = session_call_json(rt, "inc", "[7]");
    check_ok("[7] session call inc(7)", o);
    check_value("[7] session call inc(7)", o, 12.0);
    free(o);

    ps_runtime_free(rt);
    report("[7] session", before);
}

/* ------------------------------------------------------------------ */
/* 8. Multi-threaded independent runtimes                             */
/* ------------------------------------------------------------------ */

struct thread_arg {
    int id;
    int failures;
};

static void *thread_main(void *opaque) {
    struct thread_arg *arg = (struct thread_arg *)opaque;
    const size_t cap = (size_t)256u * 1024u;
    uint8_t *buf = (uint8_t *)malloc(cap + 1u);
    char src[512];
    double want = 4960.0 + 2.0 * (double)arg->id;
    int it;

    if (buf == NULL) {
        arg->failures += THREAD_ITERS;
        return NULL;
    }

    for (it = 0; it < THREAD_ITERS; it++) {
        uint64_t rt = ps_runtime_new();
        int m;
        int64_t n;

        if (rt == 0) {
            arg->failures++;
            continue;
        }

        m = snprintf(src, sizeof src,
                     "let s = 0;\n"
                     "for (let i = 0; i < 100; i = i + 1) { s = s + i; }\n"
                     "function mk(n) { return function (d) { return n + d; }; }\n"
                     "const f = mk(%d);\n"
                     "const o = JSON.parse(JSON.stringify({ a: [1, 2, 3], b: %d }));\n"
                     "return s + f(7) + o.a[2] + o.b;\n",
                     arg->id, arg->id);
        if (m <= 0 || (size_t)m >= sizeof src) {
            arg->failures++;
            ps_runtime_free(rt);
            continue;
        }

        n = ps_runtime_eval(rt, (const uint8_t *)src, (size_t)m, buf, cap);
        if (n <= 0 || (uint64_t)n > (uint64_t)cap) {
            arg->failures++;
        } else {
            char *json;
            double got = 0.0;
            int ok = 0;
            buf[(size_t)n] = '\0';
            json = (char *)buf;
            if (!json_bool(json, "ok", &ok) || !ok) {
                arg->failures++;
            } else if (!json_number(json, "value", &got)) {
                arg->failures++;
            } else if (got != want) {
                arg->failures++;
            }
        }

        ps_runtime_free(rt);
    }

    free(buf);
    return NULL;
}

static void test_8_threads(void) {
    int before = g_failures;
    ps_thread_t threads[THREAD_COUNT];
    struct thread_arg args[THREAD_COUNT];
    int created[THREAD_COUNT];
    int failures = 0;
    int i;

    printf("\n[8] %d POSIX threads x %d programs, each on its own runtime\n", THREAD_COUNT, THREAD_ITERS);

    for (i = 0; i < THREAD_COUNT; i++) {
        args[i].id = i;
        args[i].failures = 0;
        created[i] = 0;
    }

    for (i = 0; i < THREAD_COUNT; i++) {
        int rc = ps_thread_create(&threads[i], thread_main, &args[i]);
        if (rc != 0) {
            failf("pthread_create(%d) failed: %d", i, rc);
            args[i].failures = 1;
        } else {
            created[i] = 1;
        }
    }

    for (i = 0; i < THREAD_COUNT; i++) {
        if (created[i]) {
            int rc = ps_thread_join(threads[i]);
            if (rc != 0) {
                failf("pthread_join(%d) failed: %d", i, rc);
                args[i].failures = 1;
            }
        }
        failures += args[i].failures;
    }

    check(failures == 0, "every thread produced exact results on its own runtime");
    report("[8] threads", before);
}

/* ------------------------------------------------------------------ */
/* 9. C-ABI safety: bad input, GC accounting, threaded sessions       */
/* ------------------------------------------------------------------ */

struct abi_thread_arg {
    int id;
    int failures;
};

/*
 * One worker's session: start it, mutate its state, snapshot it, restore the bytes on a fresh
 * runtime, then settle the restored state. Every value is derived from the thread id, so a
 * runtime shared by mistake cannot produce the expected answers.
 */
static void *abi_thread_main(void *opaque) {
    struct abi_thread_arg *arg = (struct abi_thread_arg *)opaque;
    const size_t snap_cap = (size_t)4u << 20;
    uint8_t *snap = (uint8_t *)malloc(snap_cap);
    int it;

    if (snap == NULL) {
        arg->failures += ABI_THREAD_ITERS;
        return NULL;
    }

    for (it = 0; it < ABI_THREAD_ITERS; it++) {
        const int base = arg->id * 1000 + it;
        char src[256];
        uint64_t rt1;
        uint64_t rt2;
        int64_t n;
        int m;
        char *o;

        m = snprintf(src, sizeof src,
                     "let n = %d;\n"
                     "return { inc(d) { n += d; return n; } };",
                     base);
        if (m <= 0 || (size_t)m >= sizeof src) {
            arg->failures++;
            continue;
        }

        rt1 = ps_runtime_new();
        if (rt1 == 0) {
            arg->failures++;
            continue;
        }

        o = session_start_source(rt1, src);
        if (o == NULL) {
            arg->failures++;
            ps_runtime_free(rt1);
            continue;
        }
        {
            int ok = 0;
            if (!json_bool(o, "ok", &ok) || !ok) {
                arg->failures++;
            }
        }
        free(o);

        o = session_call_json(rt1, "inc", "[5]");
        {
            int ok = 0;
            double got = 0.0;
            if (o == NULL || !json_bool(o, "ok", &ok) || !ok || !json_number(o, "value", &got) ||
                got != (double)(base + 5)) {
                arg->failures++;
            }
        }
        free(o);

        n = ps_runtime_snapshot_to_bytes(rt1, snap, snap_cap);
        if (n <= 0 || (uint64_t)n > (uint64_t)snap_cap) {
            arg->failures++;
            ps_runtime_free(rt1);
            continue;
        }

        rt2 = ps_runtime_new();
        if (rt2 == 0) {
            arg->failures++;
            ps_runtime_free(rt1);
            continue;
        }
        if (ps_runtime_snapshot_from_bytes(rt2, snap, (size_t)n) != 0) {
            arg->failures++;
        }

        o = session_call_json(rt2, "inc", "[7]");
        {
            int ok = 0;
            double got = 0.0;
            if (o == NULL || !json_bool(o, "ok", &ok) || !ok || !json_number(o, "value", &got) ||
                got != (double)(base + 12)) {
                arg->failures++;
            }
        }
        free(o);

        ps_runtime_free(rt1);
        ps_runtime_free(rt2);
    }

    free(snap);
    return NULL;
}

static void test_9_abi_safety(void) {
    int before = g_failures;
    const uint8_t bad_utf8[] = {0x66u, 0x6fu, 0x6fu, 0xffu, 0xfeu};
    const size_t bad_len = sizeof bad_utf8;
    const char *bad_bindings = "{not json";
    uint8_t *buf = (uint8_t *)malloc(OUT_CAP);
    uint64_t rt;
    uint64_t heap_bytes;
    uint64_t collected;
    char msg[256];
    char *o;
    int i;

    printf("\n[9] C-ABI safety: bad UTF-8, bad bindings, GC accounting, threaded sessions\n");

    if (buf == NULL) {
        failf("no buffer for the ABI safety checks");
        report("[9] abi safety", before);
        return;
    }

    rt = ps_runtime_new();
    check(rt != 0, "runtime for the ABI safety checks");
    if (rt == 0) {
        free(buf);
        report("[9] abi safety", before);
        return;
    }

    /* Invalid UTF-8 is refused with PS_ERR_ARG and never reaches the runtime. */
    check(ps_runtime_eval(rt, bad_utf8, bad_len, buf, OUT_CAP) == PS_ERR_ARG,
          "ps_runtime_eval refuses invalid UTF-8 with PS_ERR_ARG");
    check(ps_runtime_eval_resumable(rt, bad_utf8, bad_len, buf, OUT_CAP) == PS_ERR_ARG,
          "ps_runtime_eval_resumable refuses invalid UTF-8 with PS_ERR_ARG");
    check(ps_runtime_compile(rt, bad_utf8, bad_len) == PS_ERR_ARG,
          "ps_runtime_compile refuses invalid UTF-8 with PS_ERR_ARG");
    check(ps_runtime_set_bindings_json(rt, bad_utf8, bad_len) == PS_ERR_ARG,
          "ps_runtime_set_bindings_json refuses invalid UTF-8 with PS_ERR_ARG");
    check(ps_session_start(rt, bad_utf8, bad_len, buf, OUT_CAP) == PS_ERR_ARG,
          "ps_session_start refuses invalid UTF-8 with PS_ERR_ARG");

    o = eval_source(rt, "return 6 * 7;");
    check_ok("[9] runtime survives bad UTF-8", o);
    check_value("[9] runtime survives bad UTF-8", o, 42.0);
    free(o);

    /* Malformed bindings are stored as text and refused when a run installs them. */
    check(ps_runtime_set_bindings_json(rt, (const uint8_t *)bad_bindings, strlen(bad_bindings)) == 0,
          "ps_runtime_set_bindings_json accepts the text and defers JSON validation");
    o = eval_source(rt, "return 1;");
    check_error_kind("[9] malformed bindings", o, "ExecutionFailure");
    check(o != NULL && json_string(o, "message", msg, sizeof msg) != 0 && strstr(msg, "Bindings") != NULL,
          "the malformed-bindings failure names the bindings");
    free(o);

    check(ps_runtime_set_bindings_json(rt, (const uint8_t *)"[]", (size_t)2) == 0,
          "ps_runtime_set_bindings_json accepts non-object JSON as text");
    o = eval_source(rt, "return 1;");
    check_error_kind("[9] array bindings", o, "ExecutionFailure");
    free(o);

    ps_runtime_free(rt);

    /* A fresh runtime with valid bindings installs them as globals. */
    rt = ps_runtime_new();
    check(rt != 0, "runtime with valid bindings");
    if (rt != 0) {
        check(ps_runtime_set_bindings_json(rt, (const uint8_t *)"{\"answer\":42}",
                                           strlen("{\"answer\":42}")) == 0,
              "valid bindings JSON is accepted");
        o = eval_source(rt, "return answer;");
        check_ok("[9] bindings installed", o);
        check_value("[9] bindings installed", o, 42.0);
        free(o);
        ps_runtime_free(rt);
    }

    /* GC and heap accounting. */
    rt = ps_runtime_new();
    check(rt != 0, "runtime for GC accounting");
    if (rt != 0) {
        check(ps_runtime_heap_bytes(rt) == 0u, "a fresh runtime reports no measured heap");
        check(ps_runtime_heap_bytes(0u) == 0u, "ps_runtime_heap_bytes(handle 0) == 0");
        check(ps_runtime_gc_collect(0u) == 0u, "ps_runtime_gc_collect(handle 0) == 0");

        o = session_start_source(rt,
                                 "const keep = new Array(1024).fill(0);\n"
                                 "return { size() { return keep.length; } };");
        check_ok("[9] GC session start", o);
        free(o);

        heap_bytes = ps_runtime_heap_bytes(rt);
        check(heap_bytes > 0u, "an active session reports a non-zero heap size");

        collected = ps_runtime_gc_collect(rt);
        check(collected > 0u, "ps_runtime_gc_collect measures the live heap");
        check(ps_runtime_heap_bytes(rt) == collected,
              "ps_runtime_heap_bytes matches the last collection");

        o = session_call_json(rt, "size", "[]");
        check_ok("[9] session after GC", o);
        check_value("[9] session after GC", o, 1024.0);
        free(o);
        ps_runtime_free(rt);
    }

    free(buf);

    /* Four threads, each with its own session and its own snapshot bytes. */
    {
        ps_thread_t threads[THREAD_COUNT];
        struct abi_thread_arg args[THREAD_COUNT];
        int created[THREAD_COUNT];
        int failures = 0;

        for (i = 0; i < THREAD_COUNT; i++) {
            args[i].id = i;
            args[i].failures = 0;
            created[i] = 0;
        }

        for (i = 0; i < THREAD_COUNT; i++) {
            int rc = ps_thread_create(&threads[i], abi_thread_main, &args[i]);
            if (rc != 0) {
                failf("pthread_create(%d) failed: %d", i, rc);
                args[i].failures = 1;
            } else {
                created[i] = 1;
            }
        }

        for (i = 0; i < THREAD_COUNT; i++) {
            if (created[i]) {
                int rc = ps_thread_join(threads[i]);
                if (rc != 0) {
                    failf("pthread_join(%d) failed: %d", i, rc);
                    args[i].failures = 1;
                }
            }
            failures += args[i].failures;
        }

        check(failures == 0,
              "every thread snapshotted and restored its own session with exact state");
    }

    report("[9] abi safety", before);
}

/* ------------------------------------------------------------------ */
/* [10] --cdylib trap isolation (untrusted plugins MUST NOT kill host)*/
/* ------------------------------------------------------------------ */

typedef struct {
    int id;
    int failures;
} trap_thread_arg_t;

static void *trap_thread_main(void *p) {
    trap_thread_arg_t *a = (trap_thread_arg_t *)p;
    for (int iter = 0; iter < 5; iter++) {
        int64_t r = ps_runtime_trap_self_test((uint32_t)(iter + 1));
        if (r != -6) { a->failures++; return NULL; }
        uint8_t msg[512];
        int64_t mlen = ps_last_trap_error(msg, sizeof(msg) - 1);
        if (mlen <= 0) { a->failures++; return NULL; }
        msg[(size_t)(mlen < 511 ? mlen : 511)] = '\0';
        if (!strstr((const char *)msg, "trap:")) { a->failures++; return NULL; }
        /* Immediately evaluate normal JS on the same thread after trap recovery! */
        uint64_t rt = ps_runtime_new();
        uint8_t out[512];
        const char *src = "return 20 + 22;";
        int64_t n = ps_runtime_eval(rt, (const uint8_t *)src, strlen(src), out, sizeof(out) - 1);
        if (n <= 0) { ps_runtime_free(rt); a->failures++; return NULL; }
        out[(size_t)(n < 511 ? n : 511)] = '\0';
        if (!strstr((const char *)out, "\"value\":42")) { ps_runtime_free(rt); a->failures++; return NULL; }
        ps_runtime_free(rt);
    }
    return NULL;
}

static void test_10_trap_isolation(void) {
    int before = g_failures;
    printf("\n[10] --cdylib trap isolation (host survival + thread-local recovery)\n");

    check(ps_runtime_trap_self_test(0) == 0, "trap_self_test(0) succeeds cleanly");

    /* Deliberately trigger a real Blood bounds-check trap inside libpsychoscript_blood! */
    int64_t rc = ps_runtime_trap_self_test(1);
    check(rc == -6, "real Blood bounds-check trap caught and returned PS_ERR_TRAP (-6)");

    uint8_t msg[512];
    int64_t mlen = ps_last_trap_error(msg, sizeof(msg) - 1);
    check(mlen > 0, "ps_last_trap_error returned trap diagnostic");
    if (mlen > 0) {
        msg[(size_t)(mlen < 511 ? mlen : 511)] = '\0';
        check(strstr((const char *)msg, "bounds") != NULL || strstr((const char *)msg, "trap:") != NULL,
              "trap diagnostic names bounds_check/trap");
    }

    /* Host continues running JS cleanly right after the caught trap! */
    uint64_t rt = ps_runtime_new();
    uint8_t out[1024];
    const char *src = "return 6 * 7;";
    int64_t n = ps_runtime_eval(rt, (const uint8_t *)src, strlen(src), out, sizeof(out) - 1);
    check(n > 0, "eval succeeds immediately after caught trap");
    if (n > 0) {
        out[(size_t)(n < 1023 ? n : 1023)] = '\0';
        check(strstr((const char *)out, "\"value\":42") != NULL, "post-trap eval returned 42");
    }
    ps_runtime_free(rt);

    /* 4 POSIX threads concurrently triggering and recovering from traps! */
    ps_thread_t th[4];
    trap_thread_arg_t ta[4];
    int tc[4] = {0, 0, 0, 0};
    for (int i = 0; i < 4; i++) {
        ta[i].id = i;
        ta[i].failures = 0;
        if (ps_thread_create(&th[i], trap_thread_main, &ta[i]) == 0) {
            tc[i] = 1;
        } else {
            ta[i].failures = 1;
        }
    }
    int tf = 0;
    for (int i = 0; i < 4; i++) {
        if (tc[i] && ps_thread_join(th[i]) != 0) ta[i].failures++;
        tf += ta[i].failures;
    }
    check(tf == 0, "4 concurrent threads caught traps and recovered cleanly");

    report("[10] trap isolation", before);
}

/* ------------------------------------------------------------------ */
/* [11] C-ABI labels, control-flow Take/Abort, derivation Give, snap  */
/* ------------------------------------------------------------------ */

typedef struct {
    int mode; /* 0=allow, 1=take_true, 2=abort */
    int calls;
    int saw_parts;
    int saw_origin;
} c_lbl_ctx_t;

static int64_t c_decide_cb(
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len) {
    c_lbl_ctx_t *ctx = (c_lbl_ctx_t *)(uintptr_t)user_data;
    ctx->calls++;
    char buf[4096];
    size_t cp = json_len < sizeof(buf) - 1 ? json_len : sizeof(buf) - 1;
    memcpy(buf, json_ptr, cp);
    buf[cp] = '\0';
    if (strstr(buf, "\"parts\":")) ctx->saw_parts++;
    if (strstr(buf, "\"origin\":")) ctx->saw_origin++;
    if (ctx->mode == 1 && strstr(buf, "\"Branch\"")) return 1; /* Take(true) */
    if (ctx->mode == 2 && strstr(buf, "\"Branch\"")) {
        const char *msg = "PlanCut\ncut from C hook";
        size_t n = strlen(msg);
        if (n + 1 <= out_len) { memcpy(out_ptr, msg, n + 1); }
        return 4; /* Abort */
    }
    return 0; /* Allow */
}

static int64_t c_derive_cb(
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len) {
    (void)user_data;
    char buf[4096];
    size_t cp = json_len < sizeof(buf) - 1 ? json_len : sizeof(buf) - 1;
    memcpy(buf, json_ptr, cp);
    buf[cp] = '\0';
    if (strstr(buf, "\"op\":\"typeof\"")) {
        const char *given = "\"declassified_number\"";
        size_t n = strlen(given);
        if (n <= out_len) { memcpy(out_ptr, given, n); return (int64_t)n; }
    }
    return 0; /* Allow */
}

static void test_11_c_labels_and_hooks(void) {
    int before = g_failures;
    printf("\n[11] C-ABI labels, control-flow Take/Abort, derivation Give & snapshot\n");

    const char *bind = "{\"p\":{\"__ps_labeled\":true,\"value\":\"\",\"labels\":[\"pending:arn\"]},\"n\":{\"__ps_labeled\":true,\"value\":50,\"labels\":[\"pending:n\"]}}";
    uint8_t out[4096];

    /* 1. Take(true) on falsy pending string + derivation Give on typeof */
    uint64_t rt = ps_runtime_new();
    c_lbl_ctx_t ctx = { 1, 0, 0, 0 };
    check(ps_runtime_set_label_hook(rt, 1, (uint64_t)(uintptr_t)&c_decide_cb, (uint64_t)(uintptr_t)&ctx) == 0,
          "ps_runtime_set_label_hook ok");
    const char *picks = "[\"pending:\"]";
    check(ps_runtime_set_derive_hook(rt, (const uint8_t *)picks, strlen(picks), (uint64_t)(uintptr_t)&c_derive_cb, 0) == 0,
          "ps_runtime_set_derive_hook ok");
    check(ps_runtime_set_bindings_json(rt, (const uint8_t *)bind, strlen(bind)) == 0, "labeled bindings ok");
    const char *src1 = "const t = typeof n; const cmp = n > 10; const u = `pre-${p}/x`; if (p) { if (cmp) { if (u) return t; } } return 'no';";
    int64_t n1 = ps_runtime_eval(rt, (const uint8_t *)src1, strlen(src1), out, sizeof(out) - 1);
    check(n1 > 0, "labeled eval succeeded");
    if (n1 > 0) {
        out[(size_t)(n1 < 4095 ? n1 : 4095)] = '\0';
        check(strstr((const char *)out, "\"declassified_number\"") != NULL, "Take(true) + Give returned declassified_number");
    }
    check(ctx.calls >= 1, "C label decide hook was invoked");
    check(ctx.saw_parts >= 1, "C label hook observed UTF-16 string parts");
    check(ctx.saw_origin >= 1, "C label hook observed 1-step derivation origin");

    /* 2. Abort skips catch/finally */
    ctx.mode = 2;
    const char *src2 = "try { if (p) return 1; } catch (e) { return 'caught'; } finally { console.log('fin'); }";
    int64_t n2 = ps_runtime_eval(rt, (const uint8_t *)src2, strlen(src2), out, sizeof(out) - 1);
    check(n2 > 0, "abort eval returned diagnostic envelope");
    if (n2 > 0) {
        out[(size_t)(n2 < 4095 ? n2 : 4095)] = '\0';
        check(strstr((const char *)out, "\"PlanCut\"") != NULL && strstr((const char *)out, "cut from C hook") != NULL,
              "Abort produced PlanCut diagnostic skipping catch/finally");
    }
    ps_runtime_free(rt);

    report("[11] C-ABI labels/hooks", before);
}

/* ------------------------------------------------------------------ */
/* [12] C-ABI psychoscript-std (secrets, sealedBox, fs, process, SSRF)*/
/* ------------------------------------------------------------------ */

static void test_12_c_std(void) {
    int before = g_failures;
    printf("\n[12] C-ABI psychoscript-std (secrets, crypto.sealedBox, process, fetch SSRF)\n");

    uint64_t rt = ps_runtime_new();
    const char *std_cfg = "{\"env\":{\"TOK\":\"hunter2\"},\"http_restricted\":true,\"http_deny_private_ips\":true}";
    check(ps_runtime_enable_std(rt, (const uint8_t *)std_cfg, strlen(std_cfg), 0, 0) == 0,
          "ps_runtime_enable_std ok");

    const char *src =
        "const t = env.get('TOK', { secret: true });"
        "const hex = '8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a';"
        "const pub = new Uint8Array(32);"
        "for (let i = 0; i < 32; i++) pub[i] = parseInt(hex.slice(i*2, i*2+2), 16);"
        "const box = await crypto.sealedBox(pub, t);"
#ifdef _WIN32
        "const ex = await process.exec(['cmd.exe', '/d', '/s', '/c', '(<nul set /p =%T%) & exit /b 0'], { env: { T: t } });"
#else
        "const ex = await process.exec(['/bin/sh', '-c', 'printf %s \"$T\"'], { env: { T: t } });"
#endif
        "let ssrf = ''; try { await fetch('http://127.0.0.1:9999/'); } catch (e) { ssrf = e.message; }"
        "return { h: t.startsWith('__secret_'), blen: box.length, out: ex.stdout, ssrf: ssrf.includes('private or reserved') };";
    uint8_t out[4096];
    int64_t n = ps_runtime_eval(rt, (const uint8_t *)src, strlen(src), out, sizeof(out) - 1);
    check(n > 0, "std eval succeeded");
    if (n > 0) {
        out[(size_t)(n < 4095 ? n : 4095)] = '\0';
        check(strstr((const char *)out, "\"h\":true") != NULL, "secret handle minted");
        check(strstr((const char *)out, "\"blen\":55") != NULL, "sealedBox produced 55-byte ciphertext");
        check(strstr((const char *)out, "\"out\":\"[secret]\"") != NULL, "process.exec redacted secret");
        check(strstr((const char *)out, "\"ssrf\":true") != NULL, "fetch blocked loopback private IP");
        check(strstr((const char *)out, "hunter2") == NULL, "plaintext secret never leaked");
    }
    ps_runtime_free(rt);

    report("[12] C-ABI psychoscript-std", before);
}

/* ------------------------------------------------------------------ */
/* [13] C-ABI plan mode, max_array_length, module hook, >64KiB reply  */
/* ------------------------------------------------------------------ */

extern int64_t ps_host_write_reply(const uint8_t *ptr, size_t len);

typedef struct {
    int big_calls;
    int mod_calls;
} c_ext_ctx_t;

static int64_t c_big_non_idempotent_cb(
    uint64_t user_data, uint64_t call_id,
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *args_ptr, size_t args_len,
    const uint8_t *lent_ptr, size_t lent_len, uint32_t lent_kind,
    uint8_t *out_ptr, size_t out_len) {
    (void)call_id; (void)path_ptr; (void)path_len;
    (void)args_ptr; (void)args_len; (void)lent_ptr; (void)lent_len; (void)lent_kind;
    (void)out_ptr; (void)out_len;
    c_ext_ctx_t *ctx = (c_ext_ctx_t *)(uintptr_t)user_data;
    ctx->big_calls++;
    /* 100 KiB JSON string delivered in ONE call without HOST_FLAG_IDEMPOTENT! */
    size_t body = 102400;
    uint8_t *buf = (uint8_t *)malloc(body + 2);
    if (!buf) return -2;
    buf[0] = '"';
    memset(buf + 1, 'Z', body);
    buf[body + 1] = '"';
    int64_t rc = ps_host_write_reply(buf, body + 2);
    free(buf);
    return rc;
}

static int64_t c_interrupt_cb(
    uint64_t user_data, uint64_t call_id,
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *args_ptr, size_t args_len,
    const uint8_t *lent_ptr, size_t lent_len, uint32_t lent_kind,
    uint8_t *out_ptr, size_t out_len) {
    (void)user_data; (void)call_id; (void)path_ptr; (void)path_len;
    (void)args_ptr; (void)args_len; (void)lent_ptr; (void)lent_len; (void)lent_kind;
    (void)out_ptr; (void)out_len;
    return -101; /* PS_CB_INTERRUPT */
}

static int64_t c_module_cb(
    uint64_t user_data,
    const uint8_t *name_ptr, size_t name_len,
    uint8_t *out_ptr, size_t out_len) {
    c_ext_ctx_t *ctx = (c_ext_ctx_t *)(uintptr_t)user_data;
    ctx->mod_calls++;
    if (name_len == 7 && memcmp(name_ptr, "mod/add", 7) == 0) {
        const char *code = "return { add(a, b) { return a + b; } };";
        size_t n = strlen(code);
        if (n <= out_len) memcpy(out_ptr, code, n);
        return (int64_t)n;
    }
    return -3;
}

static void test_13_dax_review_c_abi(void) {
    int before = g_failures;
    printf("\n[13] C-ABI plan mode, max_array_length, __ps_module, Interrupt & >64KiB TLS reply\n");

    uint64_t rt = ps_runtime_new();
    c_ext_ctx_t ctx = { 0, 0 };
    uint8_t out[4096];

    /* 1. Plan mode via C-ABI */
    const char *nc = "no clock in plan";
    const char *nr = "no random in plan";
    check(ps_runtime_set_plan_mode(rt, 1, (const uint8_t *)nc, strlen(nc), (const uint8_t *)nr, strlen(nr)) == 0,
          "ps_runtime_set_plan_mode ok");
    const char *src_pm =
        "let c = '', r = '';"
        "try { Date.now(); } catch (e) { c = e.message; }"
        "try { Math.random(); } catch (e) { r = e.message; }"
        "const d = new Date(2026, 0, 1, 12);"
        "return { c, r, loc: d.toLocaleString(), tz: d.getTimezoneOffset() };";
    int64_t npm = ps_runtime_eval(rt, (const uint8_t *)src_pm, strlen(src_pm), out, sizeof(out) - 1);
    check(npm > 0, "plan mode eval ok");
    if (npm > 0) {
        out[(size_t)(npm < 4095 ? npm : 4095)] = '\0';
        check(strstr((const char *)out, "no clock in plan") != NULL, "plan mode refused Date.now()");
        check(strstr((const char *)out, "no random in plan") != NULL, "plan mode refused Math.random()");
        check(strstr((const char *)out, "1/1/2026, 12:00:00 PM") != NULL, "plan mode toLocaleString is UTC");
    }

    /* 2. max_array_length = 2^30 */
    check(ps_runtime_set_max_array_length(rt, 1073741824ULL) == 0, "ps_runtime_set_max_array_length(2^30) ok");
    const char *src_arr = "return new Array(1073741824).length;";
    int64_t narr = ps_runtime_eval(rt, (const uint8_t *)src_arr, strlen(src_arr), out, sizeof(out) - 1);
    check(narr > 0, "2^30 array eval ok");
    if (narr > 0) {
        out[(size_t)(narr < 4095 ? narr : 4095)] = '\0';
        check(strstr((const char *)out, "1073741824") != NULL, "2^30 array length preserved");
    }

    /* 3. __ps_module caching + single-call >64 KiB non-idempotent host callback */
    check(ps_runtime_set_module_hook(rt, (uint64_t)(uintptr_t)&c_module_cb, (uint64_t)(uintptr_t)&ctx) == 0,
          "ps_runtime_set_module_hook ok");
    check(ps_runtime_register_host_fn(rt, (const uint8_t *)"bigOnce", 7, 0, HOST_FLAG_SYNC,
                                      (uint64_t)(uintptr_t)&c_big_non_idempotent_cb, (uint64_t)(uintptr_t)&ctx) == 0,
          "register non-idempotent bigOnce ok");
    check(ps_runtime_register_host_fn(rt, (const uint8_t *)"cutNow", 6, 0, HOST_FLAG_SYNC,
                                      (uint64_t)(uintptr_t)&c_interrupt_cb, 0) == 0,
          "register cutNow interrupt ok");
    const char *src_mod = "const m1 = __ps_module('mod/add'); const m2 = __ps_module('mod/add'); return { same: m1 === m2, sum: m1.add(19, 23), big: bigOnce().length };";
    int64_t nmod = ps_runtime_eval(rt, (const uint8_t *)src_mod, strlen(src_mod), out, sizeof(out) - 1);
    check(nmod > 0, "module + >64KiB eval ok");
    if (nmod > 0) {
        out[(size_t)(nmod < 4095 ? nmod : 4095)] = '\0';
        check(strstr((const char *)out, "\"same\":true") != NULL, "__ps_module cached module");
        check(strstr((const char *)out, "\"sum\":42") != NULL, "__ps_module exported closure worked");
        check(strstr((const char *)out, "\"big\":102400") != NULL, ">64KiB non-idempotent reply succeeded");
    }
    check(ctx.mod_calls == 1, "C module hook invoked exactly once");
    check(ctx.big_calls == 1, ">64KiB non-idempotent host callback invoked exactly once");

    /* 4. Uncatchable PS_CB_INTERRUPT skips catch & finally */
    const char *src_int = "try { cutNow(); } catch (e) { console.log('c'); } finally { console.log('f'); }";
    int64_t nint = ps_runtime_eval(rt, (const uint8_t *)src_int, strlen(src_int), out, sizeof(out) - 1);
    check(nint > 0, "interrupt eval returned envelope");
    if (nint > 0) {
        out[(size_t)(nint < 4095 ? nint : 4095)] = '\0';
        check(strstr((const char *)out, "\"ExecutionFailure\"") != NULL
              && strstr((const char *)out, "The run was interrupted.") != NULL
              && strstr((const char *)out, "\"logs\":[]") != NULL,
              "PS_CB_INTERRUPT aborted uncatchably with ExecutionFailure without running catch/finally");
    }

    /* 5. Opt-in erasable TypeScript stripping (#356 + #407) */
    uint64_t ts_rt = ps_runtime_new();
    check(ts_rt != 0, "ts runtime created");
    check(ps_runtime_set_typescript(ts_rt, 1) == 0, "ps_runtime_set_typescript(1) ok");
    const char *src_ts = "export default interface A { x: number }\ntype N = number;\nconst v: N = (40 as N) + 2;\nreturn v;";
    int64_t nts = ps_runtime_eval(ts_rt, (const uint8_t *)src_ts, strlen(src_ts), out, sizeof(out) - 1);
    check(nts > 0, "ts eval returned envelope");
    if (nts > 0) {
        out[(size_t)(nts < 4095 ? nts : 4095)] = '\0';
        check(strstr((const char *)out, "\"ok\":true") != NULL && strstr((const char *)out, "42") != NULL,
              "ts eval erased interface/type/as and returned 42");
    }
    const char *src_ts_bad = "enum E { A }\nreturn 1;";
    int64_t ntsb = ps_runtime_eval(ts_rt, (const uint8_t *)src_ts_bad, strlen(src_ts_bad), out, sizeof(out) - 1);
    check(ntsb > 0, "ts unsupported eval returned envelope");
    if (ntsb > 0) {
        out[(size_t)(ntsb < 4095 ? ntsb : 4095)] = '\0';
        check(strstr((const char *)out, "\"UnsupportedSyntax\"") != NULL,
              "ts enum rejected with UnsupportedSyntax");
    }
    ps_runtime_free(ts_rt);

    ps_runtime_free(rt);
    report("[13] C-ABI Dax review extensions", before);
}

/* ------------------------------------------------------------------ */
/* main                                                               */
/* ------------------------------------------------------------------ */

int main(void) {
    printf("PsychoScript-in-Blood C11 smoke test (ABI v1)\n");
    printf("=============================================\n");

    test_1_abi_and_handles();
    test_2_eval_and_errors();
    test_3_upload_lending();
    test_4_namespace();
    test_5_limits();
    test_6_suspend_snapshot();
    test_7_session();
    test_8_threads();
    test_9_abi_safety();
    test_10_trap_isolation();
    test_11_c_labels_and_hooks();
    test_12_c_std();
    test_13_dax_review_c_abi();

    printf("\n---------------------------------------------\n");
    printf("%d checks, %d failure(s)\n", g_checks, g_failures);
    if (g_failures == 0) {
        printf("ALL TESTS PASSED\n");
        return 0;
    }
    printf("SMOKE TEST FAILED\n");
    return 1;
}