/* exec(argv, input = null) (DOCS 5.10): a program found as `v2 app.v2` finds it (PATH only, never
 * the current folder), run in a session of its own with its output captured, as
 * src/runtime/builtins.rs `exec` and src/engines/process.rs `run_captured_as` do on Linux. */
#include "v2rt.h"

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <dirent.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#ifdef __COSMOPOLITAN__
#include <cosmo.h>
#define ON_LINUX IsLinux()
#else
#define ON_LINUX 1
#endif
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

uint32_t v2_utf8_next(const char *s, size_t n, size_t *i);
void v2_joined_path(Buf *out, const char *cwd, const char *name, size_t n);
int v2_extension(const char *s, size_t n, size_t *k, size_t *e);
extern char **environ;

/* The group of the program exec runs, for the stop path (6.5): killed with V2. */
volatile pid_t v2_exec_group;

static size_t read_cap(void) {
#ifdef V2_DEBUG
    const char *t = getenv("V2_TEST_MAX_READ");
    if (t && *t) {
        char *end;
        unsigned long long v = strtoull(t, &end, 10);
        if (!*end && *t != '-' && *t != '+') return (size_t)v;
    }
#endif
    return (size_t)1 << 30;
}

char *v2_os_path(const char *p, size_t n);

/* stat and access of a path as the OS is given it (v2_os_path: Cosmopolitan's `/zip`). */
static int os_stat(const char *p, struct stat *st) {
    char *z = v2_os_path(p, strlen(p));
    int r = stat(z, st);
    free(z);
    return r;
}

static int os_access(const char *p, int mode) {
    char *z = v2_os_path(p, strlen(p));
    int r = access(z, mode);
    free(z);
    return r;
}

static int is_regular(const char *p) {
    struct stat st;
    return os_stat(p, &st) == 0 && S_ISREG(st.st_mode);
}

static int has_sep(const char *s, size_t n) { return memchr(s, '/', n) || memchr(s, '\\', n); }

/* engines::resolve::first_program: a name with a separator from the current folder (a regular
 * file), else the first executable regular file of that name in PATH's absolute folders. */
static int first_program(const char *name, size_t n, const char *path, const char *cwd, Buf *out) {
    if (has_sep(name, n)) {
        Buf p = {0};
        v2_joined_path(&p, cwd, name, n);
        if (is_regular(p.p)) {
            *out = p;
            return 1;
        }
        free(p.p);
        return 0;
    }
    if (!path) return 0;
    const char *d = path;
    for (;;) {
        const char *colon = strchr(d, ':');
        size_t dn = colon ? (size_t)(colon - d) : strlen(d);
        if (dn && d[0] == '/') {
            Buf p = {0};
            v2_buf_add(&p, d, dn);
            if (p.p[p.len - 1] != '/') v2_buf_add(&p, "/", 1);
            v2_buf_add(&p, name, n);
            if (is_regular(p.p) && os_access(p.p, X_OK) == 0) {
                *out = p;
                return 1;
            }
            free(p.p);
        }
        if (!colon) return 0;
        d = colon + 1;
    }
}

static int lower_is(const char *s, size_t n, const char *word) {
    size_t m = strlen(word);
    if (n != m) return 0;
    for (size_t i = 0; i < n; i++)
        if ((s[i] >= 'A' && s[i] <= 'Z' ? s[i] + 32 : s[i]) != word[i]) return 0;
    return 1;
}

/* A command of the shell (`cd`, `export`), not a program: what to write instead. */
static int shell_command_hint(Str *name, Str **words, size_t nw, Buf *h) {
    static const char *const SH[] = {"alias", "cd", "eval", "export", "set", "source", "ulimit", "umask", "unalias", "unset"};
    int found = 0;
    for (size_t i = 0; i < sizeof SH / sizeof *SH && !found; i++) found = lower_is(name->p, name->len, SH[i]);
    if (!found) return 0;
    if (lower_is(name->p, name->len, "cd") || lower_is(name->p, name->len, "chdir")) {
        Buf line = {0};
        v2_buf_str(&line, "cd ");
        if (nw > 1) v2_buf_add(&line, words[1]->p, words[1]->len);
        else v2_buf_str(&line, "folder");
        v2_buf_str(&line, " && program");
        v2_buf_add(h, "'", 1);
        v2_buf_add(h, name->p, name->len);
        v2_buf_str(h, "' is a command of the shell, not a program: to run a program in another folder, write exec([\"sh\", \"-c\", ");
        v2_quoted(h, line.p, line.len);
        v2_buf_str(h, "])");
        free(line.p);
        return 1;
    }
    Buf all = {0};
    for (size_t i = 0; i < nw; i++) {
        if (i) v2_buf_add(&all, " ", 1);
        v2_buf_add(&all, words[i]->p, words[i]->len);
    }
    v2_buf_add(h, "'", 1);
    v2_buf_add(h, name->p, name->len);
    v2_buf_str(h, "' is a command of the shell, not a program: write exec([\"sh\", \"-c\", ");
    v2_quoted(h, all.p ? all.p : "", all.len);
    v2_buf_str(h, "])");
    free(all.p);
    return 1;
}

/* The exec call that runs a script through its program, by its extension. */
static int script_call(const char *name, size_t n, Buf *call, Buf *ext) {
    size_t k, e;
    if (!v2_extension(name, n, &k, &e)) return 0;
    Buf x = {0};
    v2_buf_add(&x, "", 0);
    for (size_t i = k; i < e; i++) {
        char c = name[i];
        v2_buf_add(&x, &(char){c >= 'A' && c <= 'Z' ? c + 32 : c}, 1);
    }
    Buf q = {0};
    v2_quoted(&q, name, n);
    const char *t = x.p;
    if (!strcmp(t, "ps1")) v2_buf_fmt(call, "exec([\"pwsh\", \"-File\", %s])", q.p);
    else if (!strcmp(t, "py")) v2_buf_fmt(call, "exec([\"python3\", %s]), or run its code in a @py block", q.p);
    else if (!strcmp(t, "js") || !strcmp(t, "mjs") || !strcmp(t, "cjs") || !strcmp(t, "ts") || !strcmp(t, "mts") || !strcmp(t, "cts"))
        v2_buf_fmt(call, "exec([\"node\", %s])", q.p);
    else if (!strcmp(t, "lua")) v2_buf_fmt(call, "exec([\"lua\", %s])", q.p);
    else if (!strcmp(t, "sh")) v2_buf_fmt(call, "exec([\"sh\", %s])", q.p);
    else if (!strcmp(t, "v2")) v2_buf_fmt(call, "exec([\"v2\", %s])", q.p);
    else {
        free(x.p);
        free(q.p);
        return 0;
    }
    free(q.p);
    *ext = x;
    return 1;
}

/* A file with no x bit, which exec can run only through its program (`bare`: given by its name
 * alone). */
static int unmarked_hint(const char *file, const char *shown, size_t sn, int bare, Buf *h) {
    struct stat st;
    if (os_stat(file, &st) || !S_ISREG(st.st_mode) || (st.st_mode & 0111)) return 0;
    Buf word = {0};
    int plain = 1;
    for (size_t i = 0; i < sn; i++) {
        char c = shown[i];
        if (!(((c | 32) >= 'a' && (c | 32) <= 'z') || (c >= '0' && c <= '9') || (c && strchr("._/-+", c)))) plain = 0;
    }
    if (plain) v2_buf_add(&word, shown, sn);
    else {
        v2_buf_add(&word, "'", 1);
        for (size_t i = 0; i < sn; i++) {
            if (shown[i] == '\'') v2_buf_str(&word, "'\\''");
            else v2_buf_add(&word, shown + i, 1);
        }
        v2_buf_add(&word, "'", 1);
    }
    Buf q = {0}, mark = {0}, call = {0}, ext = {0};
    v2_quoted(&q, shown, sn);
    if (bare) {
        v2_buf_str(h, "V2 doesn't look in the current folder for a bare name, and ");
        v2_buf_fmt(&mark, "mark it once with chmod +x %s and write exec([%s])", word.p, q.p);
    } else
        v2_buf_fmt(&mark, "mark it once with chmod +x %s", word.p);
    v2_buf_add(h, shown, sn);
    if (script_call(shown, sn, &call, &ext)) v2_buf_fmt(h, " isn't marked as a program: write %s, or %s", call.p, mark.p);
    else v2_buf_fmt(h, " isn't marked as a program: %s, or run it through its program, as in exec([\"sh\", %s])", mark.p, q.p);
    free(word.p);
    free(q.p);
    free(mark.p);
    free(call.p);
    free(ext.p);
    return 1;
}

/* A tool an npm package installed for the project: in node_modules/.bin of this folder or one
 * above it. */
static int npm_tool(const char *name, size_t n, const char *cwd) {
    if (has_sep(name, n) || !*cwd) return 0;
    Buf d = {0};
    v2_buf_str(&d, cwd);
    for (;;) {
        Buf p = {0};
        v2_buf_add(&p, d.p, d.len);
        if (!p.len || p.p[p.len - 1] != '/') v2_buf_add(&p, "/", 1);
        v2_buf_str(&p, "node_modules/.bin/");
        v2_buf_add(&p, name, n);
        int there = is_regular(p.p);
        free(p.p);
        if (there) {
            free(d.p);
            return 1;
        }
        char *slash = d.len > 1 ? memrchr(d.p, '/', d.len) : NULL;
        if (!slash) break;
        d.len = slash == d.p ? 1 : (size_t)(slash - d.p);
        d.p[d.len] = 0;
        if (d.len == 1 && d.p[0] == '/') {
            /* the root itself, once */
            Buf r = {0};
            v2_buf_str(&r, "/node_modules/.bin/");
            v2_buf_add(&r, name, n);
            there = is_regular(r.p);
            free(r.p);
            free(d.p);
            return there;
        }
    }
    free(d.p);
    return 0;
}

static int is_space(uint32_t c) {
    return (c >= 9 && c <= 13) || c == 0x20 || c == 0x85 || c == 0xA0 || c == 0x1680 || (c >= 0x2000 && c <= 0x200A) ||
           c == 0x2028 || c == 0x2029 || c == 0x202F || c == 0x205F || c == 0x3000;
}

/* -- running it (process.rs run_captured_as) ------------------------------------------------------ */

/* Every process of the session `sid` killed: one that only left the group is still in it. With
 * raw calls only, as the stop path runs it in a signal handler. */
#ifdef __COSMOPOLITAN__
/* Cosmopolitan (--ape): no raw getdents, so /proc is read with readdir, only where it is Linux's,
 * and never in a signal handler: the stop path asks the sweeper thread (`v2_kill_session`). */
static void kill_session_proc(pid_t sid);
static int sweep_pipe[2] = {-1, -1};
static volatile sig_atomic_t sweep_done;
static volatile pid_t sweep_sid;

static void *sweeper(void *arg) {
    (void)arg;
    for (;;) {
        char c;
        ssize_t n = read(sweep_pipe[0], &c, 1);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return NULL;
        kill_session_proc(sweep_sid);
        sweep_done = 1;
    }
}

/* From the stop handler: the sweeper kills the session's processes that left the group; at most
 * 300 ms are given to it (it may wait on a lock the stopped thread holds). */
void v2_kill_session(pid_t sid) {
    if (sweep_pipe[1] < 0) return;
    sweep_sid = sid;
    sweep_done = 0;
    char c = 1;
    if (write(sweep_pipe[1], &c, 1) != 1) return;
    for (int i = 0; i < 30 && !sweep_done; i++) {
        struct timespec ts = {0, 10 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
}

static void kill_session_proc(pid_t sid) {
    if (!IsLinux()) return;
    DIR *d = opendir("/proc");
    if (!d) return;
    struct dirent *e;
    while ((e = readdir(d))) {
        char *end;
        long p = strtol(e->d_name, &end, 10);
        if (*end || p <= 0) continue;
        if (getsid((pid_t)p) == sid) kill((pid_t)p, SIGKILL);
    }
    closedir(d);
}
#else
void v2_kill_session(pid_t sid) {
    int fd = open("/proc", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0) return;
    char buf[4096];
    for (;;) {
        long n = syscall(SYS_getdents64, fd, buf, sizeof buf);
        if (n <= 0) break;
        for (long off = 0; off < n;) {
            struct {
                uint64_t ino;
                int64_t next;
                unsigned short reclen;
                unsigned char type;
                char name[];
            } *d = (void *)(buf + off);
            long p = 0;
            int ok = d->name[0] != 0;
            for (const char *c = d->name; *c && ok; c++) {
                if (*c < '0' || *c > '9') ok = 0;
                else p = p * 10 + (*c - '0');
            }
            if (ok && p > 0 && getsid((pid_t)p) == sid) kill((pid_t)p, SIGKILL);
            off += d->reclen;
        }
    }
    close(fd);
}

static void kill_session_proc(pid_t sid) { v2_kill_session(sid); }
#endif

static void kill_tree(pid_t pid) {
    if (kill(-pid, SIGKILL) == -1 && errno == ESRCH) kill(pid, SIGKILL);
    kill_session_proc(pid);
}

typedef struct Reader {
    int fd;
    pid_t pid;
    size_t cap;
    Buf b;
    int over;
} Reader;

static void *reader(void *arg) {
    Reader *r = arg;
    char chunk[65536];
    for (;;) {
        ssize_t n = read(r->fd, chunk, sizeof chunk);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        if (r->b.len + (size_t)n > r->cap) {
            r->over = 1;
            kill_tree(r->pid);
            break;
        }
        v2_buf_add(&r->b, chunk, (size_t)n);
    }
    close(r->fd);
    return NULL;
}

typedef struct Writer {
    int fd;
    char *p;
    size_t n;
} Writer;

static void *writer(void *arg) {
    Writer *w = arg;
    v2_write_all(w->fd, w->p, w->n);
    close(w->fd);
    free(w->p);
    free(w);
    return NULL;
}

/* A thread with the stop signals blocked: only the program's thread takes them. */
static int start_thread(pthread_t *t, void *(*f)(void *), void *arg) {
    sigset_t set, old;
    sigemptyset(&set);
    sigaddset(&set, SIGINT);
    sigaddset(&set, SIGTERM);
    sigaddset(&set, SIGHUP);
    sigaddset(&set, SIGQUIT);
    pthread_sigmask(SIG_BLOCK, &set, &old);
    int r = pthread_create(t, NULL, f, arg);
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    return r;
}

/* A child's output as text: UTF-16 after its byte-order mark, else UTF-8 (what isn't, U+FFFD). */
static Str *child_text(const char *p, size_t n) {
    const unsigned char *b = (const unsigned char *)p;
    if (n >= 2 && ((b[0] == 0xFF && b[1] == 0xFE) || (b[0] == 0xFE && b[1] == 0xFF))) {
        int le = b[0] == 0xFF;
        Buf out = {0};
        v2_buf_add(&out, "", 0);
        size_t i = 2, units = (n - 2) / 2;
        for (size_t u = 0; u < units; u++) {
            size_t at = i + 2 * u;
            uint32_t c = le ? (uint32_t)(b[at] | b[at + 1] << 8) : (uint32_t)(b[at] << 8 | b[at + 1]);
            if (c >= 0xD800 && c <= 0xDBFF && u + 1 < units) {
                size_t nx = at + 2;
                uint32_t d = le ? (uint32_t)(b[nx] | b[nx + 1] << 8) : (uint32_t)(b[nx] << 8 | b[nx + 1]);
                if (d >= 0xDC00 && d <= 0xDFFF) {
                    c = 0x10000 + ((c - 0xD800) << 10) + (d - 0xDC00);
                    u++;
                }
            }
            if (c >= 0xD800 && c <= 0xDFFF) c = 0xFFFD;
            char e[4];
            size_t len;
            if (c < 0x80) {
                e[0] = (char)c;
                len = 1;
            } else if (c < 0x800) {
                e[0] = (char)(0xC0 | c >> 6);
                e[1] = (char)(0x80 | (c & 0x3F));
                len = 2;
            } else if (c < 0x10000) {
                e[0] = (char)(0xE0 | c >> 12);
                e[1] = (char)(0x80 | ((c >> 6) & 0x3F));
                e[2] = (char)(0x80 | (c & 0x3F));
                len = 3;
            } else {
                e[0] = (char)(0xF0 | c >> 18);
                e[1] = (char)(0x80 | ((c >> 12) & 0x3F));
                e[2] = (char)(0x80 | ((c >> 6) & 0x3F));
                e[3] = (char)(0x80 | (c & 0x3F));
                len = 4;
            }
            v2_buf_add(&out, e, len);
        }
        if ((n - 2) & 1) v2_buf_str(&out, "\xEF\xBF\xBD");
        return v2_buf_take(&out);
    }
    return v2_lossy(p, n);
}

typedef struct Ran {
    int code, signal, has_code, over;
    Buf out, err;
} Ran;

/* The environment the child gets: a Python program writes UTF-8 to the pipe unless the user
 * chose otherwise. Unchanged, it is V2's own, as it is; with PYTHONIOENCODING added, it is made
 * as Rust's Command makes a changed one: each name once (its last value), by name in byte order. */
static int by_name(const void *a, const void *b) {
    const char *x = *(const char *const *)a, *y = *(const char *const *)b;
    size_t xn = strchr(x + 1, '=') - x, yn = strchr(y + 1, '=') - y;
    int c = memcmp(x, y, xn < yn ? xn : yn);
    return c ? c : (xn > yn) - (xn < yn);
}

static char **child_env(void) {
    size_t ne = 0;
    while (environ && environ[ne]) ne++;
    char **envp = v2_alloc((ne + 2) * sizeof(char *));
    if (getenv("PYTHONIOENCODING")) {
        memcpy(envp, environ, ne * sizeof(char *));
        envp[ne] = NULL;
        return envp;
    }
    size_t k = 0;
    /* each name's last entry, in environ order (entries without a name and `=` are left out) */
    for (size_t i = 0; i < ne; i++) {
        const char *e = environ[i];
        const char *eq = e[0] ? strchr(e + 1, '=') : NULL;
        if (!eq) continue;
        size_t len = (size_t)(eq - e);
        int later = 0;
        for (size_t j = i + 1; j < ne && !later; j++) {
            const char *f = environ[j];
            const char *fq = f[0] ? strchr(f + 1, '=') : NULL;
            later = fq && (size_t)(fq - f) == len && !memcmp(e, f, len);
        }
        if (!later) envp[k++] = (char *)e;
    }
    envp[k++] = "PYTHONIOENCODING=utf-8";
    qsort(envp, k, sizeof *envp, by_name);
    envp[k] = NULL;
    return envp;
}

/* Run the program at `path` with `argv` (argv[0] the name as written); 0, or the errno that kept
 * it from starting. */
static int run(const char *path, char **argv, const char *input, size_t in_len, int has_input, Ran *r) {
    /* The environment the child gets: a Python program writes UTF-8 to the pipe unless the user
     * chose otherwise. */
    char **envp = child_env();
    char *os = v2_os_path(path, strlen(path));
#ifdef __COSMOPOLITAN__
    if (sweep_pipe[0] < 0 && pipe2(sweep_pipe, O_CLOEXEC) == 0) {
        pthread_t t;
        if (start_thread(&t, sweeper, NULL) == 0) pthread_detach(t);
        else {
            close(sweep_pipe[0]);
            close(sweep_pipe[1]);
            sweep_pipe[0] = sweep_pipe[1] = -1;
        }
    }
#endif
    int in[2] = {-1, -1}, out[2], err[2], rep[2];
    if (has_input) {
        if (pipe2(in, O_CLOEXEC)) return errno;
    } else {
        in[0] = open("/dev/null", O_RDONLY | O_CLOEXEC);
        if (in[0] < 0) return errno;
    }
    if (pipe2(out, O_CLOEXEC) || pipe2(err, O_CLOEXEC) || pipe2(rep, O_CLOEXEC)) {
        int e = errno;
        free(envp);
        free(os);
        return e;
    }
    pid_t host = getpid();
    /* The stop signals wait from the fork until the child is v2_exec_group, as v2 spawns under the
     * watchdog's lock (6.5): a stop in between found no group while the child's program started
     * its own (`sh -c "sleep 60 &"`), which outlived the program. Only this thread takes them. */
    sigset_t stops, old_mask;
    sigemptyset(&stops);
    sigaddset(&stops, SIGINT);
    sigaddset(&stops, SIGTERM);
    sigaddset(&stops, SIGHUP);
    sigaddset(&stops, SIGQUIT);
    pthread_sigmask(SIG_BLOCK, &stops, &old_mask);
    pid_t pid = fork();
    if (pid > 0) v2_exec_group = pid;
    if (pid != 0) pthread_sigmask(SIG_SETMASK, &old_mask, NULL);
    if (pid < 0) {
        int e = errno;
        free(envp);
        free(os);
        return e;
    }
    if (pid == 0) {
        /* Only async-signal-safe calls from here to exec. */
        int e = 0;
        if (dup2(in[0], 0) < 0 || dup2(out[1], 1) < 0 || dup2(err[1], 2) < 0) e = errno;
        /* dup2 onto the same number keeps close-on-exec: cleared, so the program has them */
        for (int k = 0; k < 3 && !e; k++) fcntl(k, F_SETFD, 0);
        if (!e) {
            signal(SIGPIPE, SIG_DFL);
            sigset_t none;
            sigemptyset(&none);
            sigprocmask(SIG_SETMASK, &none, NULL);
            if (setsid() == -1 && ON_LINUX) e = errno;
        }
        if (!e) {
            /* V2 ignores SIGXFSZ; the programs it starts behave as they would anywhere. */
            signal(SIGXFSZ, SIG_DFL);
            if (ON_LINUX && prctl(PR_SET_PDEATHSIG, SIGKILL) == -1) e = errno;
            else if (getppid() != host) _exit(1);
        }
        /* The stop signals V2 catches are the default again after exec; those ignored when V2
         * started stay ignored. */
        if (!e) {
            environ = envp;
            execvp(os, argv);
            e = errno;
        }
        ssize_t w = write(rep[1], &e, sizeof e);
        (void)w;
        _exit(1);
    }
    free(envp);
    free(os);
    close(in[0]);
    close(out[1]);
    close(err[1]);
    close(rep[1]);
    int child_err = 0;
    ssize_t got;
    do got = read(rep[0], &child_err, sizeof child_err);
    while (got < 0 && errno == EINTR);
    close(rep[0]);
    if (got == (ssize_t)sizeof child_err) {
        v2_exec_group = 0; /* before the reap: a reaped child's number may be another's */
        while (waitpid(pid, NULL, 0) < 0 && errno == EINTR) {
        }
        if (has_input) close(in[1]);
        close(out[0]);
        close(err[0]);
        return child_err;
    }
#ifdef V2_DEBUG
    /* Debug builds: where the child's program has started its own, a pause for the test of the
     * stop path (V2_TEST_EXEC_PAUSE, 22.2). */
    if (getenv("V2_TEST_EXEC_PAUSE")) {
        struct timespec ts = {0, 300 * 1000 * 1000};
        while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {
        }
    }
#endif
    size_t cap = read_cap();
    Reader ro = {out[0], pid, cap, {0}, 0}, re = {err[0], pid, cap, {0}, 0};
    pthread_t to, te, tw;
    if (has_input) {
        Writer *w = v2_alloc(sizeof *w);
        w->fd = in[1];
        w->n = in_len;
        w->p = v2_alloc(in_len ? in_len : 1);
        memcpy(w->p, input, in_len);
        if (start_thread(&tw, writer, w) == 0) pthread_detach(tw);
        else {
            close(in[1]);
            free(w->p);
            free(w);
        }
    }
    int ok_o = start_thread(&to, reader, &ro) == 0;
    if (!ok_o) reader(&ro);
    int ok_e = start_thread(&te, reader, &re) == 0;
    if (!ok_e) reader(&re);
    int status = 0;
#ifdef __COSMOPOLITAN__
    /* No waitid: reaped at once, then the rest of its group and session killed (their numbers
     * free again only once the last of them is gone). */
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
    }
    kill_tree(pid);
    v2_exec_group = 0; /* its group and session gone, the number may be another's */
    if (ok_o) pthread_join(to, NULL);
    if (ok_e) pthread_join(te, NULL);
#else
    /* Waited for unreaped, so its group's number isn't reused while the group is killed. */
    siginfo_t info;
    while (waitid(P_PID, (id_t)pid, &info, WEXITED | WNOWAIT) < 0 && errno == EINTR) {
    }
    kill_tree(pid);
    if (ok_o) pthread_join(to, NULL);
    if (ok_e) pthread_join(te, NULL);
    kill_tree(pid);
    v2_exec_group = 0; /* before the reap: a reaped child's number may be another's */
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
    }
#endif
    r->has_code = 1;
    if (WIFSIGNALED(status)) r->signal = WTERMSIG(status);
    else if (WIFEXITED(status)) r->code = WEXITSTATUS(status);
    else r->has_code = 0;
    r->over = ro.over || re.over;
    r->out = ro.b;
    r->err = re.b;
    return 0;
}

static int io_hint(Buf *msg, Buf *hint) {
    v2_fail_str("IOError", v2_buf_take(msg));
    if (hint && hint->p) v2_err->hint = v2_buf_take(hint);
    return 1;
}

int v2b_exec(V *a, int site, V *out) {
    (void)site;
    if (a[0].t == T_STR) {
        /* `exec("git status")`: its words, as the list exec takes. */
        Str *s = (Str *)a[0].o;
        size_t nw = 0, cap = 8;
        Str **words = v2_alloc(cap * sizeof *words);
        if (!memchr(s->p, 0, s->len) && is_regular(s->p)) {
            s->h.rc++;
            words[nw++] = s;
        } else {
            size_t i = 0, start = 0;
            int in = 0;
            while (i <= s->len) {
                size_t at = i;
                uint32_t c = i < s->len ? v2_utf8_next(s->p, s->len, &i) : (i++, ' ');
                if (is_space(c) || at == s->len) {
                    if (in) {
                        if (nw == cap) words = v2_realloc(words, (cap *= 2) * sizeof *words);
                        words[nw++] = v2_str_new(s->p + start, at - start);
                    }
                    in = 0;
                } else if (!in) {
                    in = 1;
                    start = at;
                }
            }
        }
        int r;
        Buf h = {0};
        if (!nw) r = v2_fail("TypeError", "exec() argument 'argv' must be a list, got str");
        else if (shell_command_hint(words[0], words, nw, &h)) {
            r = v2_fail("TypeError", "exec() argument 'argv' must be a list, got str");
            v2_err->hint = v2_buf_take(&h);
        } else {
            Buf list = {0};
            for (size_t k = 0; k < nw; k++) {
                if (k) v2_buf_str(&list, ", ");
                v2_quoted(&list, words[k]->p, words[k]->len);
            }
            Buf msg = {0};
            v2_buf_str(&msg, "exec() argument 'argv' must be a list, got str \xE2\x80\x94 as in exec([");
            v2_buf_add(&msg, list.p, list.len);
            v2_buf_str(&msg, "]): exec runs a program, without a shell");
            free(list.p);
            r = v2_fail_str("TypeError", v2_buf_take(&msg));
        }
        for (size_t k = 0; k < nw; k++) {
            V wv = v2_obj(T_STR, words[k]);
            v2_rel(&wv);
        }
        free(words);
        return r;
    }
    if (a[0].t != T_LIST) return v2_fail("TypeError", "exec() argument 'argv' must be a list, got %s", v2_type_name(a[0]));
    List *l = (List *)a[0].o;
    for (size_t i = 0; i < l->len; i++) {
        V v = l->items[i];
        if (v.t == T_STR && memchr(((Str *)v.o)->p, 0, ((Str *)v.o)->len)) {
            Buf q = {0}, msg = {0};
            v2_quoted(&q, ((Str *)v.o)->p, ((Str *)v.o)->len);
            v2_buf_fmt(&msg, "exec() argument 'argv' holds a NUL character at [%zu]: ", i);
            v2_buf_add(&msg, q.p, q.len);
            v2_buf_str(&msg, ": a program's name and arguments can't contain one");
            free(q.p);
            return v2_fail_str("ValueError", v2_buf_take(&msg));
        }
        if (v.t != T_STR) return v2_fail("TypeError", "exec() argument 'argv' must hold only str, got %s at [%zu]", v2_type_name(v), i);
    }
    if (!l->len) return v2_fail("ValueError", "exec() argument 'argv' must not be empty");
    Str *name = (Str *)l->items[0].o;
    const char *input = NULL;
    size_t in_len = 0;
    int has_input = 0;
    if (a[1].t == T_STR) {
        input = ((Str *)a[1].o)->p;
        in_len = ((Str *)a[1].o)->len;
        has_input = 1;
    } else if (a[1].t == T_BYTES) {
        input = (const char *)((Bytes *)a[1].o)->p;
        in_len = ((Bytes *)a[1].o)->len;
        has_input = 1;
    } else if (a[1].t != T_NULL)
        return v2_fail("TypeError", "exec() argument 'input' must be a str, bytes or null, got %s", v2_type_name(a[1]));
    /* The argv items as C strings. */
    size_t n = l->len;
    char **argv = v2_alloc((n + 1) * sizeof(char *));
    for (size_t i = 0; i < n; i++) {
        Str *s = (Str *)l->items[i].o;
        argv[i] = v2_alloc(s->len + 1);
        memcpy(argv[i], s->p, s->len + 1);
    }
    argv[n] = NULL;
    const char *path = getenv("PATH");
    char *cwd = getcwd(NULL, 0);
    if (!cwd) cwd = strdup("");
    Buf prog = {0};
    int r = 0;
    if (!first_program(name->p, name->len, path, cwd, &prog)) {
        Buf msg = {0}, h = {0};
        if (has_sep(name->p, name->len)) {
            Buf p = {0};
            v2_joined_path(&p, cwd, name->p, name->len);
            struct stat st;
            int there = os_stat(p.p, &st) == 0;
            if (there && S_ISDIR(st.st_mode)) {
                v2_buf_fmt(&msg, "exec: cannot start '%s': it is a folder, not a program", name->p);
                r = io_hint(&msg, NULL);
            } else if (!there) {
                v2_buf_fmt(&msg, "exec: cannot start '%s': there is no such file", name->p);
                r = io_hint(&msg, NULL);
            } else
                prog = p;
            if (r) free(p.p);
        } else {
            int unset = !path || !*path;
            if (unset)
                v2_buf_fmt(&msg, "exec: cannot start '%s': not found, as PATH isn't set: set it, or give the program's full path", name->p);
            else v2_buf_fmt(&msg, "exec: cannot start '%s': not found on PATH", name->p);
            Str **words = v2_alloc(n * sizeof *words);
            for (size_t i = 0; i < n; i++) words[i] = (Str *)l->items[i].o;
            Buf p3 = {0}, here = {0};
            Buf dotted = {0};
            v2_buf_str(&dotted, "./");
            v2_buf_add(&dotted, name->p, name->len);
            int python3 = !unset && name->len == 6 && !memcmp(name->p, "python", 6) && first_program("python3", 7, path, cwd, &p3);
            int is_here = first_program(dotted.p, dotted.len, path, cwd, &here);
            if (shell_command_hint(name, words, n, &h)) {
            } else if (python3)
                v2_buf_str(&h, "this system names it python3: write exec([\"python3\", \xE2\x80\xA6])");
            else if (is_here) {
                /* ./NAME, as the file is named */
                const char *slash = strrchr(here.p, '/');
                Buf shown = {0};
                v2_buf_str(&shown, "./");
                v2_buf_str(&shown, slash ? slash + 1 : here.p);
                Buf beside = {0};
                v2_buf_str(&beside, cwd);
                if (!beside.len || beside.p[beside.len - 1] != '/') v2_buf_add(&beside, "/", 1);
                v2_buf_str(&beside, slash ? slash + 1 : here.p);
                if (!unmarked_hint(beside.p, shown.p, shown.len, 1, &h)) {
                    v2_buf_str(&h, "V2 doesn't look in the current folder for a bare name: write exec([");
                    v2_quoted(&h, shown.p, shown.len);
                    v2_buf_str(&h, "])");
                }
                free(shown.p);
                free(beside.p);
            } else if (npm_tool(name->p, name->len, cwd)) {
                v2_buf_add(&h, name->p, name->len);
                v2_buf_str(&h, " is in node_modules/.bin, where npm puts a package's programs: run it with npx, as in exec([\"npx\", ");
                v2_quoted(&h, name->p, name->len);
                v2_buf_str(&h, ", \xE2\x80\xA6])");
            }
            free(p3.p);
            free(here.p);
            free(dotted.p);
            free(words);
            r = io_hint(&msg, &h);
        }
    }
    if (!r) {
        v2_out_flush();
        free(argv[0]);
        argv[0] = prog.p;
        prog.p = NULL;
        /* The program sees the name as written (`ls`), as from a shell: argv[0] is it, the path
         * goes to exec. */
        char *path0 = argv[0];
        char **child_argv = v2_alloc((n + 1) * sizeof(char *));
        child_argv[0] = name->p;
        for (size_t i = 1; i <= n; i++) child_argv[i] = argv[i];
        Ran ran = {0};
        int e = run(path0, child_argv, input, in_len, has_input, &ran);
        free(child_argv);
        if (e) {
            Buf msg = {0}, h = {0};
            v2_buf_fmt(&msg, "exec: cannot start '%s': %s", name->p, v2_strerror(e));
            if (e == E2BIG) v2_buf_str(&h, "pass the data another way: as input (one per line), in a file, or a part at a time");
            else if (!unmarked_hint(path0, name->p, name->len, 0, &h) && is_regular(path0)) {
                Buf call2 = {0}, ext = {0};
                if (script_call(name->p, name->len, &call2, &ext)) v2_buf_fmt(&h, "a .%s file runs through its program: write %s", ext.p, call2.p);
                free(call2.p);
                free(ext.p);
            }
            r = io_hint(&msg, &h);
        } else if (ran.over) {
            free(ran.out.p);
            free(ran.err.p);
            Buf msg = {0};
            v2_buf_str(&msg, "exec: '");
            v2_shown_path(&msg, name->p, name->len);
            v2_buf_str(&msg, "' wrote more than 1 GiB of output: send it to a file in the command, or read it in pieces in a block");
            r = io_hint(&msg, NULL);
        } else {
            int64_t code = ran.signal ? 128 + ran.signal : ran.has_code ? ran.code : -1;
            Dict *d = v2_dict_new();
            v2_dict_set(d, v2_str_cstr("code"), v2_int(code));
            v2_dict_set(d, v2_str_cstr("stdout"), v2_str(child_text(ran.out.p ? ran.out.p : "", ran.out.len)));
            v2_dict_set(d, v2_str_cstr("stderr"), v2_str(child_text(ran.err.p ? ran.err.p : "", ran.err.len)));
            free(ran.out.p);
            free(ran.err.p);
            *out = v2_obj(T_DICT, d);
        }
    }
    free(prog.p);
    for (size_t i = 0; i < n; i++) free(argv[i]);
    free(argv);
    free(cwd);
    return r;
}
