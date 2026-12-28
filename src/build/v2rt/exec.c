/* exec(argv, input = null) (DOCS 5.10): a program found as `v2 app.v2` finds it (PATH only, never
 * the current folder), run in a session of its own with its output captured, as
 * src/runtime/builtins.rs `exec` and src/engines/process.rs `run_captured_as` do on Linux. */
#include "v2rt.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

void v2_joined_path(Buf *out, const char *cwd, const char *name, size_t n);
int v2_extension(const char *s, size_t n, size_t *k, size_t *e);
extern char **environ;

/* The group of the program exec runs, for the stop path (6.5): killed with V2. */
volatile pid_t v2_exec_group;

void v2_stop_signals(int how, sigset_t *old); /* builtins.c */
int v2m_str_split(V *self, V *a, int site, V *out);

static int is_regular(const char *p) {
    struct stat st;
    return stat(p, &st) == 0 && S_ISREG(st.st_mode);
}

static int has_sep(const char *s, size_t n) { return memchr(s, '/', n) != NULL; }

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
            if (is_regular(p.p) && access(p.p, X_OK) == 0) {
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

static int has_any(const char *s, size_t n, const char *chars) {
    for (size_t i = 0; i < n; i++)
        if (s[i] && strchr(chars, s[i])) return 1;
    return 0;
}

static int has_space(const char *s, size_t n) {
    for (size_t i = 0; i < n;)
        if (v2_is_space(v2_utf8_next(s, n, &i))) return 1;
    return 0;
}

/* Items of an exec, each after a space. */
static void joined(const V *items, size_t n, Buf *line) {
    for (size_t i = 0; i < n; i++) {
        v2_buf_add(line, " ", 1);
        v2_buf_add(line, ((Str *)items[i].o)->p, ((Str *)items[i].o)->len);
    }
}

/* Words as items of an exec call. */
static void quoted_items(const V *words, size_t n, Buf *out) {
    for (size_t i = 0; i < n; i++) {
        if (i) v2_buf_str(out, ", ");
        v2_quoted(out, ((Str *)words[i].o)->p, ((Str *)words[i].o)->len);
    }
}

/* A command of the shell (`cd`, `export`), not a program: what to write instead. The `n` bytes at `rest` are what follows
 * it, `more` what comes after that. */
static int shell_command_hint(const Str *name, const char *rest, size_t n, const Buf *more, Buf *h) {
    static const char *const SH[] = {"alias", "cd", "eval", "export", "set", "source", "ulimit", "umask", "unalias", "unset"};
    const char *lower = NULL;
    for (size_t i = 0; i < sizeof SH / sizeof *SH; i++)
        if (lower_is(name->p, name->len, SH[i])) lower = SH[i];
    if (!lower) return 0;
    /* `cd` ends with its shell: the program to run there goes after it, in the same command. */
    int cd = !strcmp(lower, "cd") && !has_any(rest, n, "&;\n");
    Buf line = {0};
    if (cd) {
        const char *bar = n ? memchr(rest, '|', n) : NULL; /* `cd web || exit 1` */
        if (bar) n = bar - rest;
        v2_trim(&rest, &n);
        /* A shell reads ~ only outside quotes, and $NAME not in '…'. */
        const char *q = !has_space(rest, n) || has_any(rest, n, "`'\"\\<>") ? "" : has_any(rest, n, "$") ? "\"" : "'";
        size_t home = *q && !memcmp(rest, "~/", 2) ? 2 : 0;
        v2_buf_fmt(&line, "cd %s%s", home ? "~/" : "", q);
        v2_buf_add(&line, n ? rest + home : "folder", n ? n - home : 6);
        v2_buf_fmt(&line, "%s && program", q);
    } else {
        v2_buf_str(&line, lower);
        v2_buf_add(&line, rest, n);
        v2_buf_add(&line, more->p, more->len);
    }
    v2_buf_add(h, "'", 1);
    v2_buf_add(h, name->p, name->len);
    v2_buf_fmt(h, "' is a command of the shell, not a program: %swrite exec([\"sh\", \"-c\", ",
               cd ? "to run a program in another folder, " : "");
    v2_quoted(h, line.p, line.len);
    v2_buf_str(h, "])");
    free(line.p);
    return 1;
}

/* What follows its first word `first` in a command line. */
static const char *after(const Str *line, const Str *first, size_t *n) {
    const char *p = line->p;
    *n = line->len;
    v2_trim(&p, n);
    *n -= first->len;
    return p + first->len;
}

/* Whether only a shell reads a command line of these words as it is meant: a pipe, a quote, a `*`, a variable,
 * `NAME=value` before the program. An address has some of these signs of its own (`http://host/list?page=1&size=2`), and
 * so has a version (`requests>=2.0`). */
static int shell_line(const List *words) {
    for (size_t i = 0; i < words->len; i++) {
        const Str *w = (Str *)words->items[i].o;
        const char *signs = memmem(w->p, w->len, "://", 3) ? "|<>$`\\\"'"
                          : memmem(w->p, w->len, ">=", 2)  ? "|&;$`\\\"'"
                                                           : "|&;<>()$`\\\"'*?[]{}~";
        if (has_any(w->p, w->len, signs) || (!i && memchr(w->p, '=', w->len))) return 1;
    }
    return 0;
}

/* A program's name that holds its arguments too (`ls -l`): what to write instead. */
static int words_hint(const List *argv, const char *path, const char *cwd, Buf *h) {
    const Str *name = (Str *)argv->items[0].o;
    V words, any = V2_NULLV;
    v2m_str_split(&argv->items[0], &any, 0, &words);
    const List *w = (List *)words.o;
    int found = 0;
    if (w->len && ((Str *)w->items[0].o)->len < name->len) {
        const Str *first = (Str *)w->items[0].o;
        Buf at = {0}, more = {0};
        if (argv->len > 1) v2_buf_str(&more, " \xE2\x80\xA6");
        size_t n;
        const char *rest = after(name, first, &n);
        if (shell_command_hint(first, rest, n, &more, h)) found = 1;
        else if (memchr(first->p, '=', first->len) || first_program(first->p, first->len, path, cwd, &at)) {
            found = 1;
            if (shell_line(w)) {
                Buf line = {0};
                v2_buf_add(&line, name->p, name->len);
                v2_buf_add(&line, more.p, more.len);
                v2_buf_str(h, "exec runs a program, without a shell: write exec([\"sh\", \"-c\", ");
                v2_quoted(h, line.p, line.len);
                v2_buf_str(h, "])");
                free(line.p);
            } else {
                v2_buf_str(h, "a program and its arguments are separate items, as in exec([");
                quoted_items(w->items, w->len, h);
                v2_buf_str(h, argv->len > 1 ? ", \xE2\x80\xA6])" : "])");
            }
        }
        free(at.p);
        free(more.p);
    }
    v2_rel(&words);
    return found;
}

/* The start of a file, as much of it as the kernel reads for a `#!` line; empty when it can't be read. */
static void start_of(const char *file, char start[257]) {
    int fd = open(file, O_RDONLY | O_CLOEXEC);
    ssize_t n = fd < 0 ? 0 : read(fd, start, 256);
    if (fd >= 0) close(fd);
    start[n > 0 ? n : 0] = 0;
}

/* The program that a script's `#!` line names when it isn't there: then the script doesn't start, and the OS says so
 * of the script. Its name, or NULL. */
static Str *lost_interpreter(const char *file) {
    char start[257];
    start_of(file, start);
    if (strncmp(start, "#!", 2)) return NULL;
    char *p = start + 2 + strspn(start + 2, " \t");
    p[strcspn(p, " \t\n")] = 0;
    struct stat st;
    return *p && stat(p, &st) && errno == ENOENT ? v2_lossy(p, strlen(p)) : NULL;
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
    else if (!strcmp(t, "sh") || !strcmp(t, "bash") || !strcmp(t, "zsh")) v2_buf_fmt(call, "exec([\"%s\", %s])", t, q.p);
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
    if (stat(file, &st) || !S_ISREG(st.st_mode) || (st.st_mode & 0111)) return 0;
    Buf word = {0};
    v2_shell_word(&word, shown, sn);
    Buf q = {0}, mark = {0}, call = {0}, ext = {0};
    v2_quoted(&q, shown, sn);
    if (bare) {
        v2_buf_str(h, "V2 doesn't look in the current folder for a bare name, and ");
        v2_buf_fmt(&mark, "mark it once with chmod +x %s and write exec([%s])", word.p, q.p);
    } else
        v2_buf_fmt(&mark, "mark it once with chmod +x %s", word.p);
    v2_buf_add(h, shown, sn);
    v2_buf_str(h, " isn't marked as a program: ");
    /* Once marked, a script with a `#!` line and a compiled program start by themselves; any other file is read by sh,
     * whatever its language is. */
    char start[257];
    start_of(file, start);
    int by_itself = !strncmp(start, "#!", 2) || !strncmp(start, "\x7f" "ELF", 4);
    size_t k, e;
    if (script_call(shown, sn, &call, &ext)) {
        v2_buf_fmt(h, "write %s", call.p);
        if (by_itself || !strcmp(ext.p, "sh")) v2_buf_fmt(h, ", or %s", mark.p);
    } else if (by_itself) v2_buf_str(h, mark.p);
    else if (v2_extension(shown, sn, &k, &e)) v2_buf_fmt(h, "run it through its program, as in exec([\"PROGRAM\", %s])", q.p);
    else v2_buf_fmt(h, "%s, or run it through its program, as in exec([\"sh\", %s])", mark.p, q.p);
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
    }
    free(d.p);
    return 0;
}

/* -- running it (process.rs run_captured_as) ------------------------------------------------------ */

/* Every process of the session `sid` killed: one that only left the group is still in it. With
 * raw calls only, as the stop path runs it in a signal handler. */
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


static void kill_tree(pid_t pid) {
    if (kill(-pid, SIGKILL) == -1 && errno == ESRCH) kill(pid, SIGKILL);
    v2_kill_session(pid);
}

/* A child's output, taken from its buffer, as text: UTF-16 after its byte-order mark, else UTF-8 (what isn't, U+FFFD). */
static Str *child_text(Buf *from) {
    const unsigned char *b = (const unsigned char *)from->p;
    size_t n = from->len;
    int cut;
    Str *s;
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
            v2_utf8_put(&out, c);
        }
        if ((n - 2) & 1) v2_buf_str(&out, "\xEF\xBF\xBD");
        s = v2_buf_take(&out);
    } else if (v2_utf8_valid(b, n, &cut) == n) return v2_buf_take(from);
    else s = v2_lossy(from->p, n);
    free(from->p);
    return s;
}

typedef struct Ran {
    int code, over;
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

static void done(struct pollfd *p) {
    if (p->fd >= 0) close(p->fd);
    p->fd = -1;
}

/* A program that can't be started: what `run` made for it goes. The errno why. */
static int not_run(char **envp, const int *fd) {
    int e = errno;
    for (int i = 0; i < 8; i++)
        if (fd[i] >= 0) close(fd[i]);
    free(envp);
    return e;
}

/* Run the program at `path` with `argv` (argv[0] the name as written) and `input` (NULL: none); 0, or the
 * errno that kept it from starting. */
static int run(const char *path, char **argv, const char *input, size_t in_len, Ran *r) {
    char **envp = child_env();
    int fd[8], *in = fd, *out = fd + 2, *err = fd + 4, *rep = fd + 6;
    memset(fd, -1, sizeof fd);
    if (input ? pipe2(in, O_CLOEXEC) : (in[0] = open("/dev/null", O_RDONLY | O_CLOEXEC)) < 0) return not_run(envp, fd);
    if (pipe2(out, O_CLOEXEC) || pipe2(err, O_CLOEXEC) || pipe2(rep, O_CLOEXEC)) return not_run(envp, fd);
    pid_t host = getpid();
    /* The stop signals wait from the fork until the child is v2_exec_group, as v2 spawns under the
     * watchdog's lock (6.5): a stop in between found no group while the child's program started
     * its own (`sh -c "sleep 60 &"`), which outlived the program. Only this thread takes them. */
    sigset_t old_mask;
    v2_stop_signals(SIG_BLOCK, &old_mask);
    pid_t pid = fork();
    if (pid > 0) v2_exec_group = pid;
    if (pid != 0) pthread_sigmask(SIG_SETMASK, &old_mask, NULL);
    if (pid < 0) return not_run(envp, fd);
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
            if (setsid() == -1) e = errno;
        }
        if (!e) {
            /* V2 ignores SIGXFSZ; the programs it starts behave as they would anywhere. */
            signal(SIGXFSZ, SIG_DFL);
            if (prctl(PR_SET_PDEATHSIG, SIGKILL) == -1) e = errno;
            else if (getppid() != host) _exit(1);
        }
        /* The stop signals V2 catches are the default again after exec; those ignored when V2
         * started stay ignored. */
        if (!e) {
            environ = envp;
            execvp(path, argv);
            e = errno;
        }
        ssize_t w = write(rep[1], &e, sizeof e);
        (void)w;
        _exit(1);
    }
    free(envp);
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
        if (input) close(in[1]);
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
    /* One thread writes, reads and waits: a helper thread can fail to start under a memory limit. (fd -1: done with.) */
    struct pollfd p[4] = {{input ? in[1] : -1, POLLOUT, 0}, {out[0], POLLIN, 0}, {err[0], POLLIN, 0},
                          {(int)syscall(SYS_pidfd_open, pid, 0), POLLIN, 0}}; /* the program's end; without it, a look every 20 ms */
    if (input) fcntl(in[1], F_SETFL, O_NONBLOCK);
    for (int ended = 0;;) {
        /* The program ended: what it left behind goes with it. Unreaped, so its group's number isn't another's while the
         * group is killed. */
        siginfo_t info = {0};
        if (!ended && (waitid(P_PID, (id_t)pid, &info, WEXITED | WNOWAIT | WNOHANG) || info.si_pid)) {
            ended = 1;
            kill_tree(pid);
            done(&p[3]);
        }
        if (ended && p[1].fd < 0 && p[2].fd < 0) break;
        if (poll(p, 4, ended || p[3].fd >= 0 ? -1 : 20) <= 0) continue;
        if (p[0].revents) {
            ssize_t n = write(p[0].fd, input, in_len);
            if (n > 0) input += n, in_len -= (size_t)n;
            if (!in_len || (n < 0 && errno != EAGAIN && errno != EINTR)) done(&p[0]);
        }
        for (int k = 1; k < 3; k++) {
            int more = p[k].revents ? v2_read_on(p[k].fd, k == 1 ? &r->out : &r->err, v2_read_cap()) : 1;
            if (more == 1) continue;
            if (more == V2_PAST_CAP) {
                r->over = 1;
                kill_tree(pid);
            }
            done(&p[k]);
        }
    }
    done(&p[0]);
    kill_tree(pid); /* what a process forked while the first look went through the session */
    v2_exec_group = 0; /* before the reap: a reaped child's number may be another's */
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
    }
    r->code = WIFSIGNALED(status) ? 128 + WTERMSIG(status) : WEXITSTATUS(status);
    return 0;
}

int v2b_exec(V *a, int site, V *out) {
    /* A program with blocks: the runtime it carries runs the program, as the run does (23.6). */
    if (V2_CARRY) return v2_carried_builtin("exec", a, 2, site, out);
    if (a[0].t == T_STR) {
        /* `exec("git status")`: its words, as the list exec takes. */
        Str *s = (Str *)a[0].o;
        V words, any = V2_NULLV;
        int whole = !memchr(s->p, 0, s->len) && is_regular(s->p);
        if (whole) words = v2_obj(T_LIST, v2_list_from(&a[0], 1));
        else v2m_str_split(&a[0], &any, site, &words);
        List *w = (List *)words.o;
        Buf h = {0}, msg = {0}, more = {0};
        size_t rn = 0;
        const char *rest = whole || !w->len ? "" : after(s, (Str *)w->items[0].o, &rn);
        if (!w->len || shell_command_hint((Str *)w->items[0].o, rest, rn, &more, &h)) {
            v2_fail("TypeError", "exec() argument 'argv' must be a list, got str");
            if (h.p) v2_err->hint = v2_buf_take(&h);
        } else {
            v2_buf_str(&msg, "exec() argument 'argv' must be a list, got str \xE2\x80\x94 as in exec([");
            if (!whole && shell_line(w)) {
                v2_buf_str(&msg, "\"sh\", \"-c\", ");
                v2_quoted(&msg, s->p, s->len);
            } else quoted_items(w->items, w->len, &msg);
            v2_buf_str(&msg, "]): exec runs a program, without a shell");
            v2_fail_str("TypeError", v2_buf_take(&msg));
        }
        v2_rel(&words);
        return 1;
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
    if (a[1].t == T_STR) {
        input = ((Str *)a[1].o)->p;
        in_len = ((Str *)a[1].o)->len;
    } else if (a[1].t == T_BYTES) {
        input = (const char *)((Bytes *)a[1].o)->p;
        in_len = ((Bytes *)a[1].o)->len;
    } else if (a[1].t != T_NULL)
        return v2_fail("TypeError", "exec() argument 'input' must be a str, bytes or null, got %s", v2_type_name(a[1]));
    /* The items as C strings: the program sees the name as written (`ls`), as from a shell. */
    size_t n = l->len;
    char **argv = v2_alloc((n + 1) * sizeof(char *));
    for (size_t i = 0; i < n; i++) argv[i] = ((Str *)l->items[i].o)->p;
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
            int there = stat(p.p, &st) == 0, why = there ? 0 : errno;
            if (there && S_ISDIR(st.st_mode)) {
                v2_buf_fmt(&msg, "exec: cannot start '%s': it is a folder, not a program", name->p);
                r = v2_io_fail(&msg, NULL);
            } else if (why == ENOENT || why == ENOTDIR) {
                v2_buf_fmt(&msg, "exec: cannot start '%s': ", name->p);
                if (!v2_shorthand(name->p, name->len, &msg, &h)) {
                    v2_buf_str(&msg, "there is no such file");
                    if (!words_hint(l, path, cwd, &h)) v2_unexpanded_hint(name->p, name->len, &h);
                }
                r = v2_io_fail(&msg, &h);
            } else /* (Through a folder that may not be entered: starting it gives the OS's reason.) */
                prog = p;
            if (r) free(p.p);
        } else {
            int unset = !path || !*path;
            if (unset)
                v2_buf_fmt(&msg, "exec: cannot start '%s': not found, as PATH isn't set: set it, or give the program's full path", name->p);
            else v2_buf_fmt(&msg, "exec: cannot start '%s': not found on PATH", name->p);
            Buf p3 = {0}, here = {0};
            Buf dotted = {0};
            v2_buf_str(&dotted, "./");
            v2_buf_add(&dotted, name->p, name->len);
            int python3 = !unset && name->len == 6 && !memcmp(name->p, "python", 6) && first_program("python3", 7, path, cwd, &p3);
            int is_here = first_program(dotted.p, dotted.len, path, cwd, &here);
            Buf rest = {0}, more = {0};
            if (n > 1) joined(l->items + 1, 1, &rest);
            if (n > 2) joined(l->items + 2, n - 2, &more);
            if (shell_command_hint(name, rest.p, rest.len, &more, &h)) {
            } else if (python3)
                v2_buf_str(&h, "this system names it python3: write exec([\"python3\", \xE2\x80\xA6])");
            else if (is_here) {
                if (!unmarked_hint(here.p, dotted.p, dotted.len, 1, &h)) {
                    v2_buf_str(&h, "V2 doesn't look in the current folder for a bare name: write exec([");
                    v2_quoted(&h, dotted.p, dotted.len);
                    v2_buf_str(&h, "])");
                }
            } else if (npm_tool(name->p, name->len, cwd)) {
                v2_buf_add(&h, name->p, name->len);
                v2_buf_str(&h, " is in node_modules/.bin, where npm puts a package's programs: run it with npx, as in exec([\"npx\", ");
                v2_quoted(&h, name->p, name->len);
                v2_buf_str(&h, ", \xE2\x80\xA6])");
            } else if (!words_hint(l, path, cwd, &h)) v2_unexpanded_hint(name->p, name->len, &h);
            free(rest.p);
            free(more.p);
            free(p3.p);
            free(here.p);
            free(dotted.p);
            r = v2_io_fail(&msg, &h);
        }
    }
    if (!r) {
        v2_out_flush();
        Ran ran = {0};
        int e = run(prog.p, argv, input, in_len, &ran);
        if (e) {
            Buf msg = {0}, h = {0};
            Str *lost = e == ENOENT ? lost_interpreter(prog.p) : NULL;
            v2_buf_fmt(&msg, "exec: cannot start '%s': ", name->p);
            if (lost) {
                v2_buf_str(&msg, "its #! line names '");
                v2_shown_path(&msg, lost->p, lost->len);
                v2_buf_str(&msg, "', which isn't there");
            } else v2_buf_str(&msg, v2_strerror(e));
            if (e == E2BIG) v2_buf_str(&h, "pass the data another way: as input (one per line), in a file, or a part at a time");
            else if (lost && lost->p[lost->len - 1] == '\r') v2_buf_str(&h, "the file's lines end as on Windows (\\r\\n): save it with Unix line ends (\\n)");
            else if (lost && !strchr(lost->p, '/')) v2_buf_fmt(&h, "a #! line needs the program's full path, as in #!/usr/bin/env %s", lost->p);
            else if (!unmarked_hint(prog.p, name->p, name->len, 0, &h) && is_regular(prog.p)) {
                Buf call2 = {0}, ext = {0};
                if (script_call(name->p, name->len, &call2, &ext)) v2_buf_fmt(&h, "a .%s file runs through its program: write %s", ext.p, call2.p);
                free(call2.p);
                free(ext.p);
            }
            if (lost) v2_dec(v2_str(lost));
            r = v2_io_fail(&msg, &h);
        } else if (ran.over) {
            free(ran.out.p);
            free(ran.err.p);
            Buf msg = {0};
            v2_buf_str(&msg, "exec: '");
            v2_shown_path(&msg, name->p, name->len);
            v2_buf_str(&msg, "' wrote more than 1 GiB of output: send it to a file in the command, or read it in pieces in a block");
            r = v2_io_fail(&msg, NULL);
        } else {
            Dict *d = v2_dict_new();
            v2_dict_set(d, v2_str_cstr("code"), v2_int(ran.code));
            v2_dict_set(d, v2_str_cstr("stdout"), v2_str(child_text(&ran.out)));
            v2_dict_set(d, v2_str_cstr("stderr"), v2_str(child_text(&ran.err)));
            v2_put(out, v2_obj(T_DICT, d));
        }
    }
    free(prog.p);
    free(argv);
    free(cwd);
    return r;
}
