#define _POSIX_C_SOURCE 200809L
#if defined(__APPLE__)
#define _DARWIN_C_SOURCE 1
#endif

#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <setjmp.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#if defined(__linux__)
#include <sys/random.h>
#endif

// ---------------------------------------------------------------------------
// Host function, namespace, label-hook, and fetch-hook indirect trampolines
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

__attribute__((visibility("hidden")))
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

__attribute__((visibility("hidden")))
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

__attribute__((visibility("hidden")))
int64_t ps_c_invoke_label_decide(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return 0;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, json_ptr, json_len, out_ptr, out_len);
}

__attribute__((visibility("hidden")))
int64_t ps_c_invoke_label_derive(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *json_ptr, size_t json_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return 0;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, json_ptr, json_len, out_ptr, out_len);
}

__attribute__((visibility("hidden")))
int64_t ps_c_invoke_fetch(
    uint64_t fp,
    uint64_t user_data,
    const uint8_t *req_ptr, size_t req_len,
    uint8_t *out_ptr, size_t out_len) {
    if (fp == 0) return -1;
    return ((ps_label_hook_t)(uintptr_t)fp)(
        user_data, req_ptr, req_len, out_ptr, out_len);
}

__attribute__((visibility("hidden")))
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

__attribute__((visibility("hidden")))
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

__attribute__((visibility("hidden")))
int64_t ps_c_reply_len(void) {
    return (int64_t)g_ps_tls_reply_len;
}

__attribute__((visibility("hidden")))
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
// POSIX OS leaves for psychoscript-std (random, env, bounded fs, process, net)
// ---------------------------------------------------------------------------

static char *ps_dup_cstr(const uint8_t *p, size_t n) {
    if (memchr(p, 0, n) != NULL) return NULL;
    char *s = (char *)malloc(n + 1);
    if (!s) return NULL;
    if (n > 0) memcpy(s, p, n);
    s[n] = '\0';
    return s;
}

static uint64_t ps_mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)(ts.tv_nsec / 1000000L);
}

__attribute__((visibility("hidden")))
int64_t ps_sys_random(uint8_t *out_ptr, size_t out_len) {
    if (out_len == 0) return 0;
    if (!out_ptr) return -1;
#if defined(__APPLE__)
    arc4random_buf(out_ptr, out_len);
    return 0;
#else
    size_t off = 0;
    while (off < out_len) {
        size_t chunk = out_len - off;
        if (chunk > 256) chunk = 256;
        if (getentropy(out_ptr + off, chunk) != 0) return -1;
        off += chunk;
    }
    return 0;
#endif
}

__attribute__((visibility("hidden")))
int64_t ps_sys_env_get(
    const uint8_t *name_ptr, size_t name_len,
    uint8_t *out_ptr, size_t out_len) {
    char *name = ps_dup_cstr(name_ptr, name_len);
    if (!name) return -1;
    const char *val = getenv(name);
    free(name);
    if (!val) return -1;
    size_t vlen = strlen(val);
    size_t copy = vlen < out_len ? vlen : out_len;
    if (copy > 0 && out_ptr) memcpy(out_ptr, val, copy);
    return (int64_t)vlen;
}

// Returns >=0 (bytes read, copied min(total, out_len)), -2 if > max_bytes (TOO_LARGE),
// or -(1000 + errno) on OS error.
__attribute__((visibility("hidden")))
int64_t ps_sys_fs_read_bounded(
    const uint8_t *path_ptr, size_t path_len,
    uint64_t max_bytes,
    uint8_t *out_ptr, size_t out_len) {
    char *path = ps_dup_cstr(path_ptr, path_len);
    if (!path) return -(1000 + EINVAL);
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    free(path);
    if (fd < 0) return -(1000 + errno);

    struct stat st;
    if (fstat(fd, &st) == 0) {
        if (S_ISDIR(st.st_mode)) {
            close(fd);
            return -(1000 + EISDIR);
        }
        if (max_bytes > 0 && S_ISREG(st.st_mode) && (uint64_t)st.st_size > max_bytes) {
            close(fd);
            return -2;
        }
    }

    uint64_t total = 0;
    uint8_t scratch[65536];
    for (;;) {
        size_t want = sizeof(scratch);
        if (max_bytes > 0) {
            uint64_t rem = (max_bytes + 1ULL) - total;
            if (rem < (uint64_t)want) want = (size_t)rem;
        }
        ssize_t n = read(fd, scratch, want);
        if (n < 0) {
            if (errno == EINTR) continue;
            int e = errno;
            close(fd);
            return -(1000 + e);
        }
        if (n == 0) break;
        uint64_t un = (uint64_t)n;
        if (max_bytes > 0 && total + un > max_bytes) {
            close(fd);
            return -2;
        }
        if (out_ptr && total < (uint64_t)out_len) {
            uint64_t room = (uint64_t)out_len - total;
            uint64_t cp = un < room ? un : room;
            memcpy(out_ptr + total, scratch, (size_t)cp);
        }
        total += un;
    }
    close(fd);
    return (int64_t)total;
}

static void ps_mkdir_parents(const char *path) {
    char *dup = strdup(path);
    if (!dup) return;
    char *slash = strrchr(dup, '/');
    if (slash && slash != dup) {
        *slash = '\0';
        for (char *p = dup + 1; *p; p++) {
            if (*p == '/') {
                *p = '\0';
                mkdir(dup, 0755);
                *p = '/';
            }
        }
        mkdir(dup, 0755);
    }
    free(dup);
}

static uint64_t g_tmp_seq = 0;

__attribute__((visibility("hidden")))
int64_t ps_sys_fs_write_atomic(
    const uint8_t *path_ptr, size_t path_len,
    const uint8_t *data_ptr, size_t data_len,
    int32_t mode) {
    char *path = ps_dup_cstr(path_ptr, path_len);
    if (!path) return EINVAL;
    ps_mkdir_parents(path);

    uint64_t seq = __sync_fetch_and_add(&g_tmp_seq, 1ULL);
    size_t tlen = strlen(path) + 64;
    char *tmp = (char *)malloc(tlen);
    if (!tmp) { free(path); return ENOMEM; }
    snprintf(tmp, tlen, "%s.tmp%d-%llu", path, (int)getpid(), (unsigned long long)seq);

    mode_t open_mode = mode >= 0 ? (mode_t)(mode & 0777) : (mode_t)0644;
    int fd = open(tmp, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, open_mode);
    if (fd < 0) {
        int e = errno;
        free(tmp);
        free(path);
        return e;
    }

    size_t off = 0;
    while (off < data_len) {
        ssize_t w = write(fd, data_ptr + off, data_len - off);
        if (w < 0) {
            if (errno == EINTR) continue;
            int e = errno;
            close(fd);
            unlink(tmp);
            free(tmp);
            free(path);
            return e;
        }
        off += (size_t)w;
    }
    if (mode >= 0) {
        (void)fchmod(fd, (mode_t)(mode & 07777));
    }
    if (close(fd) != 0) {
        int e = errno;
        unlink(tmp);
        free(tmp);
        free(path);
        return e;
    }
    if (rename(tmp, path) != 0) {
        int e = errno;
        unlink(tmp);
        free(tmp);
        free(path);
        return e;
    }
    free(tmp);
    free(path);
    return 0;
}

// Writes "type\tsize\tmtimeMs\tmode" into out_ptr; returns len >= 0, -2 for ENOENT, or -(1000+errno).
__attribute__((visibility("hidden")))
int64_t ps_sys_fs_stat(
    const uint8_t *path_ptr, size_t path_len,
    uint8_t *out_ptr, size_t out_len) {
    char *path = ps_dup_cstr(path_ptr, path_len);
    if (!path) return -(1000 + EINVAL);
    struct stat st;
    int rc = lstat(path, &st);
    int e = errno;
    free(path);
    if (rc != 0) {
        if (e == ENOENT) return -2;
        return -(1000 + e);
    }
    const char *kind = "other";
    if (S_ISLNK(st.st_mode)) kind = "symlink";
    else if (S_ISDIR(st.st_mode)) kind = "directory";
    else if (S_ISREG(st.st_mode)) kind = "file";
    uint64_t mtime_ms = (uint64_t)st.st_mtime * 1000ULL;
#if defined(__APPLE__)
    mtime_ms += (uint64_t)(st.st_mtimespec.tv_nsec / 1000000L);
#else
    mtime_ms += (uint64_t)(st.st_mtim.tv_nsec / 1000000L);
#endif
    char buf[128];
    int n = snprintf(buf, sizeof(buf), "%s\t%llu\t%llu\t%u",
        kind, (unsigned long long)st.st_size, (unsigned long long)mtime_ms, (unsigned)(st.st_mode & 07777));
    if (n < 0) return -(1000 + EIO);
    size_t cp = (size_t)n < out_len ? (size_t)n : out_len;
    if (cp > 0 && out_ptr) memcpy(out_ptr, buf, cp);
    return (int64_t)n;
}

// Writes "type\tname\n..." into out_ptr; returns total bytes or -(1000+errno).
__attribute__((visibility("hidden")))
int64_t ps_sys_fs_list(
    const uint8_t *path_ptr, size_t path_len,
    uint8_t *out_ptr, size_t out_len) {
    char *path = ps_dup_cstr(path_ptr, path_len);
    if (!path) return -(1000 + EINVAL);
    DIR *dir = opendir(path);
    if (!dir) {
        int e = errno;
        free(path);
        return -(1000 + e);
    }
    size_t pos = 0;
    struct dirent *ent;
    while ((ent = readdir(dir)) != NULL) {
        if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) continue;
        size_t full_len = strlen(path) + 1 + strlen(ent->d_name) + 1;
        char *full = (char *)malloc(full_len);
        const char *kind = "other";
        if (full) {
            snprintf(full, full_len, "%s/%s", path, ent->d_name);
            struct stat st;
            if (lstat(full, &st) == 0) {
                if (S_ISLNK(st.st_mode)) kind = "symlink";
                else if (S_ISDIR(st.st_mode)) kind = "directory";
                else if (S_ISREG(st.st_mode)) kind = "file";
            }
            free(full);
        }
        size_t klen = strlen(kind);
        size_t nlen = strlen(ent->d_name);
        size_t row = klen + 1 + nlen + 1;
        if (out_ptr && pos + row <= out_len) {
            memcpy(out_ptr + pos, kind, klen);
            out_ptr[pos + klen] = '\t';
            memcpy(out_ptr + pos + klen + 1, ent->d_name, nlen);
            out_ptr[pos + klen + 1 + nlen] = '\n';
        }
        pos += row;
    }
    closedir(dir);
    free(path);
    return (int64_t)pos;
}

static int ps_rm_tree(const char *path) {
    struct stat st;
    if (lstat(path, &st) != 0) return errno == ENOENT ? 0 : errno;
    if (!S_ISDIR(st.st_mode)) {
        return unlink(path) == 0 ? 0 : errno;
    }
    DIR *dir = opendir(path);
    if (!dir) return errno;
    struct dirent *ent;
    int err = 0;
    while ((ent = readdir(dir)) != NULL) {
        if (strcmp(ent->d_name, ".") == 0 || strcmp(ent->d_name, "..") == 0) continue;
        size_t flen = strlen(path) + 1 + strlen(ent->d_name) + 1;
        char *full = (char *)malloc(flen);
        if (!full) { err = ENOMEM; break; }
        snprintf(full, flen, "%s/%s", path, ent->d_name);
        err = ps_rm_tree(full);
        free(full);
        if (err != 0) break;
    }
    closedir(dir);
    if (err != 0) return err;
    return rmdir(path) == 0 ? 0 : errno;
}

// Returns 1 if removed, 0 if missing (ENOENT), or -(1000+errno) on error.
__attribute__((visibility("hidden")))
int64_t ps_sys_fs_remove(
    const uint8_t *path_ptr, size_t path_len,
    int32_t recursive) {
    char *path = ps_dup_cstr(path_ptr, path_len);
    if (!path) return -(1000 + EINVAL);
    struct stat st;
    if (lstat(path, &st) != 0) {
        int e = errno;
        free(path);
        if (e == ENOENT) return 0;
        return -(1000 + e);
    }
    int err = 0;
    if (S_ISDIR(st.st_mode)) {
        if (recursive) err = ps_rm_tree(path);
        else err = (rmdir(path) == 0) ? 0 : errno;
    } else {
        err = (unlink(path) == 0) ? 0 : errno;
    }
    free(path);
    if (err != 0) return -(1000 + err);
    return 1;
}

static void ps_store_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xFFU);
    p[1] = (uint8_t)((v >> 8) & 0xFFU);
    p[2] = (uint8_t)((v >> 16) & 0xFFU);
    p[3] = (uint8_t)((v >> 24) & 0xFFU);
}

static char **ps_split_nul_vec(const uint8_t *buf, size_t len, uint32_t count) {
    char **vec = (char **)calloc((size_t)count + 1, sizeof(char *));
    if (!vec) return NULL;
    size_t pos = 0;
    for (uint32_t i = 0; i < count; i++) {
        if (pos > len) { free(vec); return NULL; }
        const uint8_t *z = (const uint8_t *)memchr(buf + pos, 0, len - pos);
        if (!z) { free(vec); return NULL; }
        vec[i] = (char *)(buf + pos);
        pos = (size_t)(z - buf) + 1;
    }
    vec[count] = NULL;
    return vec;
}

static void ps_exec_in_child(char **argv, char **envp) {
    if (strchr(argv[0], '/') != NULL) {
        execve(argv[0], argv, envp);
        return;
    }
    const char *path_env = NULL;
    for (size_t i = 0; envp[i] != NULL; i++) {
        if (strncmp(envp[i], "PATH=", 5) == 0) {
            path_env = envp[i] + 5;
            break;
        }
    }
    if (!path_env || path_env[0] == '\0') {
        path_env = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin";
    }
    const char *p = path_env;
    char cand[4096];
    int last_err = ENOENT;
    while (*p) {
        const char *colon = strchr(p, ':');
        size_t dlen = colon ? (size_t)(colon - p) : strlen(p);
        size_t alen = strlen(argv[0]);
        if (dlen + 1 + alen + 1 < sizeof(cand)) {
            if (dlen > 0) {
                memcpy(cand, p, dlen);
                cand[dlen] = '/';
                memcpy(cand + dlen + 1, argv[0], alen + 1);
            } else {
                memcpy(cand, argv[0], alen + 1);
            }
            execve(cand, argv, envp);
            if (errno != ENOENT && errno != ENOTDIR) last_err = errno;
        }
        if (!colon) break;
        p = colon + 1;
    }
    errno = last_err;
}

// Binary result layout in out_ptr (24-byte header + stdout + stderr):
// [0] status_tag: 0=exited, 1=timeout, 2=spawn_err
// [1] out_cut: 0=whole, 1=within_lookahead, 2=beyond_buffer
// [2] err_cut: 0=whole, 1=within_lookahead, 2=beyond_buffer
// [3] has_code (1) | has_signal (2)
// [4..8] exit_code (i32 LE)
// [8..12] signal_num (i32 LE)
// [12..16] spawn_errno (i32 LE)
// [16..20] stdout_len (u32 LE)
// [20..24] stderr_len (u32 LE)
// [24..] stdout_bytes, then stderr_bytes
__attribute__((visibility("hidden")))
int64_t ps_sys_proc_exec(
    const uint8_t *argv_buf, size_t argv_len, uint32_t argv_count,
    const uint8_t *env_buf, size_t env_len, uint32_t env_count,
    const uint8_t *cwd_ptr, size_t cwd_len,
    const uint8_t *stdin_ptr, size_t stdin_len, int32_t has_stdin,
    uint64_t timeout_ms,
    uint64_t cap_bytes,
    uint64_t lookahead_bytes,
    uint8_t *out_ptr, size_t out_len) {
    if (out_len < 24 || !out_ptr || argv_count == 0) return -1;
    memset(out_ptr, 0, 24);

    char **argv = ps_split_nul_vec(argv_buf, argv_len, argv_count);
    char **envp = ps_split_nul_vec(env_buf, env_len, env_count);
    char *cwd = cwd_len > 0 ? ps_dup_cstr(cwd_ptr, cwd_len) : NULL;
    if (!argv || !envp) {
        free(argv); free(envp); free(cwd);
        return -1;
    }

    int in_pipe[2] = {-1, -1};
    int out_pipe[2] = {-1, -1};
    int err_pipe[2] = {-1, -1};
    int exec_pipe[2] = {-1, -1};

    if ((has_stdin && pipe(in_pipe) != 0) || pipe(out_pipe) != 0 || pipe(err_pipe) != 0 || pipe(exec_pipe) != 0) {
        int e = errno;
        if (in_pipe[0] >= 0) { close(in_pipe[0]); close(in_pipe[1]); }
        if (out_pipe[0] >= 0) { close(out_pipe[0]); close(out_pipe[1]); }
        if (err_pipe[0] >= 0) { close(err_pipe[0]); close(err_pipe[1]); }
        if (exec_pipe[0] >= 0) { close(exec_pipe[0]); close(exec_pipe[1]); }
        free(argv); free(envp); free(cwd);
        out_ptr[0] = 2;
        ps_store_u32_le(out_ptr + 12, (uint32_t)e);
        return 24;
    }
    fcntl(exec_pipe[1], F_SETFD, FD_CLOEXEC);

    pid_t pid = fork();
    if (pid < 0) {
        int e = errno;
        if (in_pipe[0] >= 0) { close(in_pipe[0]); close(in_pipe[1]); }
        close(out_pipe[0]); close(out_pipe[1]);
        close(err_pipe[0]); close(err_pipe[1]);
        close(exec_pipe[0]); close(exec_pipe[1]);
        free(argv); free(envp); free(cwd);
        out_ptr[0] = 2;
        ps_store_u32_le(out_ptr + 12, (uint32_t)e);
        return 24;
    }

    if (pid == 0) {
        // Child process
        setpgid(0, 0);
        if (has_stdin) {
            dup2(in_pipe[0], STDIN_FILENO);
            close(in_pipe[0]); close(in_pipe[1]);
        } else {
            int dn = open("/dev/null", O_RDONLY);
            if (dn >= 0) { dup2(dn, STDIN_FILENO); close(dn); }
        }
        dup2(out_pipe[1], STDOUT_FILENO);
        dup2(err_pipe[1], STDERR_FILENO);
        close(out_pipe[0]); close(out_pipe[1]);
        close(err_pipe[0]); close(err_pipe[1]);
        close(exec_pipe[0]);

        if (cwd && chdir(cwd) != 0) {
            int e = errno;
            (void)write(exec_pipe[1], &e, sizeof(e));
            _exit(127);
        }
        ps_exec_in_child(argv, envp);
        int e = errno;
        (void)write(exec_pipe[1], &e, sizeof(e));
        _exit(127);
    }

    // Parent process
    if (has_stdin) close(in_pipe[0]);
    close(out_pipe[1]);
    close(err_pipe[1]);
    close(exec_pipe[1]);
    free(argv); free(envp); free(cwd);

    // Check exec_pipe for spawn failure
    int child_errno = 0;
    ssize_t en = read(exec_pipe[0], &child_errno, sizeof(child_errno));
    close(exec_pipe[0]);
    if (en == (ssize_t)sizeof(child_errno) && child_errno != 0) {
        if (has_stdin) close(in_pipe[1]);
        close(out_pipe[0]);
        close(err_pipe[0]);
        int st = 0;
        waitpid(pid, &st, 0);
        out_ptr[0] = 2;
        ps_store_u32_le(out_ptr + 12, (uint32_t)child_errno);
        return 24;
    }

    if (has_stdin) fcntl(in_pipe[1], F_SETFL, O_NONBLOCK);
    fcntl(out_pipe[0], F_SETFL, O_NONBLOCK);
    fcntl(err_pipe[0], F_SETFL, O_NONBLOCK);

    uint64_t keep_limit = cap_bytes + lookahead_bytes;
    uint8_t *so_buf = (uint8_t *)malloc(keep_limit > 0 ? (size_t)keep_limit : 1);
    uint8_t *se_buf = (uint8_t *)malloc(keep_limit > 0 ? (size_t)keep_limit : 1);
    uint64_t so_len = 0, so_total = 0;
    uint64_t se_len = 0, se_total = 0;
    size_t in_off = 0;
    int in_open = has_stdin ? 1 : 0;
    int out_open = 1, err_open = 1;
    if (in_open && stdin_len == 0) {
        close(in_pipe[1]);
        in_open = 0;
    }

    uint64_t start_ms = ps_mono_ms();
    int timed_out = 0;
    int reaped = 0;
    int wstatus = 0;
    uint8_t tmp[16384];

    while (in_open || out_open || err_open || !reaped) {
        uint64_t elapsed = ps_mono_ms() - start_ms;
        if (elapsed >= timeout_ms) {
            timed_out = 1;
            kill(-pid, SIGKILL);
            kill(pid, SIGKILL);
            break;
        }
        int wait_ms = (int)(timeout_ms - elapsed);
        if (wait_ms > 10) wait_ms = 10;

        struct pollfd fds[3];
        int nfds = 0;
        int idx_in = -1, idx_out = -1, idx_err = -1;
        if (in_open)  { idx_in = nfds;  fds[nfds].fd = in_pipe[1];  fds[nfds].events = POLLOUT; nfds++; }
        if (out_open) { idx_out = nfds; fds[nfds].fd = out_pipe[0]; fds[nfds].events = POLLIN;  nfds++; }
        if (err_open) { idx_err = nfds; fds[nfds].fd = err_pipe[0]; fds[nfds].events = POLLIN;  nfds++; }

        if (nfds > 0) {
            int pr = poll(fds, (nfds_t)nfds, wait_ms);
            if (pr > 0) {
                if (idx_in >= 0 && (fds[idx_in].revents & (POLLOUT | POLLERR | POLLHUP))) {
                    ssize_t w = write(in_pipe[1], stdin_ptr + in_off, stdin_len - in_off);
                    if (w > 0) {
                        in_off += (size_t)w;
                        if (in_off >= stdin_len) { close(in_pipe[1]); in_open = 0; }
                    } else if (w < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR) {
                        close(in_pipe[1]); in_open = 0;
                    }
                }
                if (idx_out >= 0 && (fds[idx_out].revents & (POLLIN | POLLHUP | POLLERR))) {
                    ssize_t r = read(out_pipe[0], tmp, sizeof(tmp));
                    if (r > 0) {
                        uint64_t ur = (uint64_t)r;
                        if (so_buf && so_len < keep_limit) {
                            uint64_t room = keep_limit - so_len;
                            uint64_t cp = ur < room ? ur : room;
                            memcpy(so_buf + so_len, tmp, (size_t)cp);
                            so_len += cp;
                        }
                        so_total += ur;
                    } else if (r == 0 || (r < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR)) {
                        close(out_pipe[0]); out_open = 0;
                    }
                }
                if (idx_err >= 0 && (fds[idx_err].revents & (POLLIN | POLLHUP | POLLERR))) {
                    ssize_t r = read(err_pipe[0], tmp, sizeof(tmp));
                    if (r > 0) {
                        uint64_t ur = (uint64_t)r;
                        if (se_buf && se_len < keep_limit) {
                            uint64_t room = keep_limit - se_len;
                            uint64_t cp = ur < room ? ur : room;
                            memcpy(se_buf + se_len, tmp, (size_t)cp);
                            se_len += cp;
                        }
                        se_total += ur;
                    } else if (r == 0 || (r < 0 && errno != EAGAIN && errno != EWOULDBLOCK && errno != EINTR)) {
                        close(err_pipe[0]); err_open = 0;
                    }
                }
            }
        } else if (!reaped) {
            struct timespec ts = { 0, 5000000 }; // 5ms
            nanosleep(&ts, NULL);
        }

        if (!reaped) {
            pid_t wp = waitpid(pid, &wstatus, WNOHANG);
            if (wp == pid) reaped = 1;
        }
    }

    if (in_open) close(in_pipe[1]);
    if (out_open) close(out_pipe[0]);
    if (err_open) close(err_pipe[0]);
    if (!reaped) {
        waitpid(pid, &wstatus, 0);
    }

    if (timed_out) {
        free(so_buf); free(se_buf);
        out_ptr[0] = 1;
        return 24;
    }

    out_ptr[0] = 0;
    out_ptr[1] = so_total <= cap_bytes ? 0 : (so_total <= keep_limit ? 1 : 2);
    out_ptr[2] = se_total <= cap_bytes ? 0 : (se_total <= keep_limit ? 1 : 2);
    if (WIFEXITED(wstatus)) {
        out_ptr[3] = 1;
        ps_store_u32_le(out_ptr + 4, (uint32_t)WEXITSTATUS(wstatus));
    } else if (WIFSIGNALED(wstatus)) {
        out_ptr[3] = 2;
        ps_store_u32_le(out_ptr + 8, (uint32_t)WTERMSIG(wstatus));
    }

    size_t max_payload = out_len - 24;
    uint64_t cp_out = so_len;
    if (cp_out > (uint64_t)max_payload) cp_out = (uint64_t)max_payload;
    uint64_t cp_err = se_len;
    if (cp_out + cp_err > (uint64_t)max_payload) cp_err = (uint64_t)max_payload - cp_out;
    ps_store_u32_le(out_ptr + 16, (uint32_t)cp_out);
    ps_store_u32_le(out_ptr + 20, (uint32_t)cp_err);
    if (cp_out > 0 && so_buf) memcpy(out_ptr + 24, so_buf, (size_t)cp_out);
    if (cp_err > 0 && se_buf) memcpy(out_ptr + 24 + cp_out, se_buf, (size_t)cp_err);
    free(so_buf); free(se_buf);
    return (int64_t)(24 + cp_out + cp_err);
}

// Resolves host via getaddrinfo, writing newline-separated IPv4/IPv6 strings into out_ptr.
__attribute__((visibility("hidden")))
int64_t ps_sys_dns_resolve(
    const uint8_t *host_ptr, size_t host_len,
    uint8_t *out_ptr, size_t out_len) {
    char *host = ps_dup_cstr(host_ptr, host_len);
    if (!host) return -1;
    struct addrinfo hints;
    memset(&hints, 0, sizeof(hints));
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_family = AF_UNSPEC;
    struct addrinfo *res = NULL;
    int rc = getaddrinfo(host, NULL, &hints, &res);
    free(host);
    if (rc != 0 || !res) return -1;
    size_t pos = 0;
    char ipbuf[INET6_ADDRSTRLEN];
    for (struct addrinfo *p = res; p != NULL; p = p->ai_next) {
        const void *addr = NULL;
        if (p->ai_family == AF_INET) addr = &((struct sockaddr_in *)p->ai_addr)->sin_addr;
        else if (p->ai_family == AF_INET6) addr = &((struct sockaddr_in6 *)p->ai_addr)->sin6_addr;
        else continue;
        if (!inet_ntop(p->ai_family, addr, ipbuf, sizeof(ipbuf))) continue;
        size_t ilen = strlen(ipbuf);
        if (out_ptr && pos + ilen + 1 <= out_len) {
            memcpy(out_ptr + pos, ipbuf, ilen);
            out_ptr[pos + ilen] = '\n';
        }
        pos += ilen + 1;
    }
    freeaddrinfo(res);
    return (int64_t)pos;
}

// Connects directly to verified IP (IPv4 or IPv6) + port, sends raw HTTP/1.1 bytes, reads response.
// Returns total response bytes (>=0), -2 if > max_resp, -3 on timeout, -1 on network error.
__attribute__((visibility("hidden")))
int64_t ps_sys_http_exchange(
    const uint8_t *ip_ptr, size_t ip_len,
    uint32_t port,
    int32_t is_ipv6,
    const uint8_t *req_ptr, size_t req_len,
    uint32_t timeout_ms,
    uint64_t max_resp,
    uint8_t *out_ptr, size_t out_len) {
    char *ip = ps_dup_cstr(ip_ptr, ip_len);
    if (!ip) return -1;

    int family = is_ipv6 ? AF_INET6 : AF_INET;
    int fd = socket(family, SOCK_STREAM, 0);
    if (fd < 0) { free(ip); return -1; }
    int one = 1;
    (void)setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
#if defined(SO_NOSIGPIPE)
    (void)setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
#endif
    fcntl(fd, F_SETFL, O_NONBLOCK);

    int crc = -1;
    if (is_ipv6) {
        struct sockaddr_in6 sa6;
        memset(&sa6, 0, sizeof(sa6));
        sa6.sin6_family = AF_INET6;
        sa6.sin6_port = htons((uint16_t)port);
        if (inet_pton(AF_INET6, ip, &sa6.sin6_addr) != 1) { close(fd); free(ip); return -1; }
        crc = connect(fd, (struct sockaddr *)&sa6, sizeof(sa6));
    } else {
        struct sockaddr_in sa4;
        memset(&sa4, 0, sizeof(sa4));
        sa4.sin_family = AF_INET;
        sa4.sin_port = htons((uint16_t)port);
        if (inet_pton(AF_INET, ip, &sa4.sin_addr) != 1) { close(fd); free(ip); return -1; }
        crc = connect(fd, (struct sockaddr *)&sa4, sizeof(sa4));
    }
    free(ip);

    uint64_t start_ms = ps_mono_ms();
    if (crc < 0 && errno != EINPROGRESS) { close(fd); return -1; }
    if (crc < 0) {
        struct pollfd pfd = { fd, POLLOUT, 0 };
        int pr = poll(&pfd, 1, (int)timeout_ms);
        if (pr == 0) { close(fd); return -3; }
        if (pr < 0) { close(fd); return -1; }
        int so_err = 0;
        socklen_t slen = sizeof(so_err);
        if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen) != 0 || so_err != 0) {
            close(fd);
            return -1;
        }
    }

    // Send request
    size_t sent = 0;
    while (sent < req_len) {
        uint64_t elapsed = ps_mono_ms() - start_ms;
        if (elapsed >= timeout_ms) { close(fd); return -3; }
        struct pollfd pfd = { fd, POLLOUT, 0 };
        int pr = poll(&pfd, 1, (int)(timeout_ms - elapsed));
        if (pr == 0) { close(fd); return -3; }
        if (pr < 0) { if (errno == EINTR) continue; close(fd); return -1; }
        ssize_t w = send(fd, req_ptr + sent, req_len - sent, 0);
        if (w < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) continue;
            close(fd); return -1;
        }
        sent += (size_t)w;
    }

    // Read response until EOF (we send Connection: close)
    uint64_t total = 0;
    uint8_t buf[32768];
    for (;;) {
        uint64_t elapsed = ps_mono_ms() - start_ms;
        if (elapsed >= timeout_ms) { close(fd); return -3; }
        struct pollfd pfd = { fd, POLLIN, 0 };
        int pr = poll(&pfd, 1, (int)(timeout_ms - elapsed));
        if (pr == 0) { close(fd); return -3; }
        if (pr < 0) { if (errno == EINTR) continue; close(fd); return -1; }
        ssize_t r = recv(fd, buf, sizeof(buf), 0);
        if (r < 0) {
            if (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR) continue;
            close(fd); return -1;
        }
        if (r == 0) break;
        uint64_t ur = (uint64_t)r;
        if (max_resp > 0 && total + ur > max_resp) {
            close(fd);
            return -2;
        }
        if (out_ptr && total < (uint64_t)out_len) {
            uint64_t room = (uint64_t)out_len - total;
            uint64_t cp = ur < room ? ur : room;
            memcpy(out_ptr + total, buf, (size_t)cp);
        }
        total += ur;
    }
    close(fd);
    return (int64_t)total;
}

// ---------------------------------------------------------------------------
// --cdylib Trap Isolation Boundary (thread-local __blood_export_jmp guard)
// ---------------------------------------------------------------------------
// In `--cdylib` (`RtMode.Library`), Blood's LLVM runtime emits strong hidden TLS
// `@__blood_export_jmp`, `@__blood_export_err[1024]`, and `@__blood_trap_code`,
// which override these weak definitions at link time. In CLI / `blood test`
// (`RtMode.Program`), these weak definitions satisfy the linker cleanly.
//
// In Blood 0.0.14+, every `@export` wrapper carries its own `_setjmp` firewall.
// Depending on whether the wrapper reuses an outer `__blood_export_jmp` or arms
// its own nested frame, a trap inside `ps__inner_*` either `_longjmp`s straight
// to `_jb` or is caught by `ps__inner_*`'s wrapper, which restores
// `__blood_export_jmp`, leaves `__blood_trap_code` non-zero and
// `__blood_export_err` populated, and returns the zero sentinel `0` (before the
// outer `@export` wrapper clears both on normal return). Check both paths so
// the outer `ps_*` entry always reports `PS_ERR_TRAP` (`-6`) and preserves the
// diagnostic in `g_ps_last_trap`.

__attribute__((weak, visibility("hidden"))) _Thread_local void *__blood_export_jmp = NULL;
__attribute__((weak, visibility("hidden"))) _Thread_local char __blood_export_err[1024] = {0};
__attribute__((weak, visibility("hidden"))) _Thread_local int32_t __blood_trap_code = 0;

static _Thread_local char g_ps_last_trap[1024];
static _Thread_local size_t g_ps_last_trap_len = 0;

__attribute__((weak)) int64_t ps__inner_eval(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) { (void)rt; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_compile(uint64_t rt, const uint8_t *src, size_t src_len) { (void)rt; (void)src; (void)src_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_eval_compiled(uint64_t rt, uint32_t prog_id, uint8_t *out, size_t out_len) { (void)rt; (void)prog_id; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_eval_resumable(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) { (void)rt; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_resume_call(uint64_t rt, uint64_t call_id, uint32_t is_err, const uint8_t *ek, size_t ek_len, const uint8_t *vj, size_t vj_len, uint8_t *out, size_t out_len) { (void)rt; (void)call_id; (void)is_err; (void)ek; (void)ek_len; (void)vj; (void)vj_len; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_snapshot_to_bytes(uint64_t rt, uint8_t *out, size_t out_len) { (void)rt; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int32_t ps__inner_snapshot_from_bytes(uint64_t rt, const uint8_t *snap, size_t snap_len) { (void)rt; (void)snap; (void)snap_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_session_start(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) { (void)rt; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_session_call(uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *aj, size_t aj_len, uint8_t *out, size_t out_len) { (void)rt; (void)nm; (void)nm_len; (void)aj; (void)aj_len; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_session_eval_module(uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) { (void)rt; (void)nm; (void)nm_len; (void)src; (void)src_len; (void)out; (void)out_len; return -999999; }
__attribute__((weak)) int64_t ps__inner_trap_self_test(uint32_t kind) { (void)kind; return -999999; }

#define PS_GUARD_RECORD_TRAP() do { \
    size_t _n = strnlen(__blood_export_err, sizeof(g_ps_last_trap) - 1); \
    if (_n == 0) { \
        const char *_fb = "trap: Blood runtime trap caught at C-ABI boundary"; \
        _n = strlen(_fb); \
        memcpy(g_ps_last_trap, _fb, _n); \
    } else { \
        memcpy(g_ps_last_trap, __blood_export_err, _n); \
    } \
    g_ps_last_trap[_n] = '\0'; \
    g_ps_last_trap_len = _n; \
} while (0)

#define PS_GUARD(ret_ty, call_expr) do { \
    jmp_buf _jb; \
    void *volatile _prev = __blood_export_jmp; \
    __blood_export_err[0] = '\0'; \
    __blood_trap_code = 0; \
    if (_setjmp(_jb) == 0) { \
        __blood_export_jmp = (void *)&_jb; \
        ret_ty _r = (call_expr); \
        __blood_export_jmp = _prev; \
        if (_r == 0 && (__blood_trap_code != 0 || __blood_export_err[0] != '\0')) { \
            PS_GUARD_RECORD_TRAP(); \
            __blood_trap_code = 0; \
            __blood_export_err[0] = '\0'; \
            return (ret_ty)-6; \
        } \
        return _r; \
    } else { \
        __blood_export_jmp = _prev; \
        PS_GUARD_RECORD_TRAP(); \
        __blood_trap_code = 0; \
        __blood_export_err[0] = '\0'; \
        return (ret_ty)-6; \
    } \
} while (0)

#define PS_GUARD_I64(call_expr) PS_GUARD(int64_t, call_expr)

__attribute__((visibility("hidden")))
int64_t ps_c_read_last_trap(uint8_t *out_ptr, size_t out_len) {
    size_t n = g_ps_last_trap_len;
    if (n == 0) return 0;
    size_t cp = n < out_len ? n : out_len;
    if (cp > 0 && out_ptr) memcpy(out_ptr, g_ps_last_trap, cp);
    return (int64_t)n;
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_eval(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    if (!ps__inner_eval) return -6;
    PS_GUARD_I64(ps__inner_eval(rt, src, src_len, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_compile(uint64_t rt, const uint8_t *src, size_t src_len) {
    PS_GUARD_I64(ps__inner_compile(rt, src, src_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_eval_compiled(uint64_t rt, uint32_t prog_id, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_eval_compiled(rt, prog_id, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_eval_resumable(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_eval_resumable(rt, src, src_len, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_resume_call(uint64_t rt, uint64_t call_id, uint32_t is_err, const uint8_t *ek, size_t ek_len, const uint8_t *vj, size_t vj_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_resume_call(rt, call_id, is_err, ek, ek_len, vj, vj_len, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_snapshot_to_bytes(uint64_t rt, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_snapshot_to_bytes(rt, out, out_len));
}

__attribute__((visibility("hidden")))
int32_t ps_c_guard_snapshot_from_bytes(uint64_t rt, const uint8_t *snap, size_t snap_len) {
    PS_GUARD(int32_t, ps__inner_snapshot_from_bytes(rt, snap, snap_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_session_start(uint64_t rt, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_session_start(rt, src, src_len, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_session_call(uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *aj, size_t aj_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_session_call(rt, nm, nm_len, aj, aj_len, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_session_eval_module(uint64_t rt, const uint8_t *nm, size_t nm_len, const uint8_t *src, size_t src_len, uint8_t *out, size_t out_len) {
    PS_GUARD_I64(ps__inner_session_eval_module(rt, nm, nm_len, src, src_len, out, out_len));
}

__attribute__((visibility("hidden")))
int64_t ps_c_guard_trap_self_test(uint32_t kind) {
    PS_GUARD_I64(ps__inner_trap_self_test(kind));
}