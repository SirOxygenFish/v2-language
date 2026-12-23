/* Output, the run itself and the builtins (INTERNALS 5.10, 6.5). */
#include "v2rt.h"

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

const Program *v2_prog;

/* -- output (5.10) ------------------------------------------------------------------------------ */

#define OUT_CAP 65536
/* What the program printed and V2 holds: written when stdout is a terminal, past OUT_CAP, once
 * 100 ms old (by the flusher thread, so a line printed before a long computation reaches a file
 * or a pipe while it runs), and at the end. The flusher writes under the same lock. */
static pthread_mutex_t out_mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t out_cv = PTHREAD_COND_INITIALIZER;
static char *out_buf;
static size_t out_len, out_cap;
static int out_tty = -1, flusher_up, flusher_wake;
/* When stdout was last written (CLOCK_MONOTONIC seconds): the program's own, or the runtime's that
 * carries it, so its writes of what the languages print count too, as in a run's one `Out` (23.6). */
static volatile double own_flush;
static volatile double *flush_at = &own_flush;
#define last_flush (*flush_at)
/* The last byte written to stdout or stderr, and to stderr alone: the program's own two, or the
 * runtime's that carries it, which writes what the languages print (23.6). */
static volatile unsigned char own_last[2];
static volatile unsigned char *last_any = &own_last[0], *last_err = &own_last[1];
#define last_byte (*last_any)
#define last_err_byte (*last_err)

void v2_share_last_bytes(volatile unsigned char *any, volatile unsigned char *err, volatile double *wrote_at) {
    last_any = any;
    last_err = err;
    flush_at = wrote_at;
}

static double now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

/* Rust ignores SIGPIPE: a reader that went away ends the run with 141 (6.5), the terminal's echo
 * back on first when input(echo: false) turned it off (as the run's input() lets go of it before
 * its write's error ends the run). */
_Noreturn static void broken_pipe(void) {
    void v2_echo_back(void);
    v2_echo_back();
    extern volatile pid_t v2_exec_group;
    pid_t g = v2_exec_group;
    if (g > 0 && kill(-g, SIGKILL) == -1) kill(g, SIGKILL);
    /* The runtime that carries the program stops its languages and removes its run folder (23.6). */
    if (V2_CARRY) v2_carried_stop(141);
    _exit(141);
}

int v2_write_all(int fd, const char *p, size_t n) {
    while (n) {
        ssize_t w = write(fd, p, n);
        if (w < 0) {
            if (errno == EINTR) continue;
            return errno;
        }
        if (w == 0) return EIO;
        p += w;
        n -= (size_t)w;
    }
    return 0;
}

/* Write what is held, keeping what stdout didn't take; the lock is held. A closed stdout takes
 * everything, as Rust's does. */
static int drain_locked(void) {
    size_t done = 0;
    int e = 0;
    while (done < out_len) {
        ssize_t w = write(1, out_buf + done, out_len - done);
        if (w < 0) {
            if (errno == EINTR) continue;
            e = errno;
            break;
        }
        if (w == 0) {
            e = EIO;
            break;
        }
        done += (size_t)w;
    }
    if (e == EBADF) {
        e = 0;
        done = out_len;
    }
    if (done) last_byte = (unsigned char)out_buf[done - 1];
    memmove(out_buf, out_buf + done, out_len - done);
    out_len -= done;
    return e;
}

static void *flusher(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&out_mu);
        while (!flusher_wake) pthread_cond_wait(&out_cv, &out_mu);
        flusher_wake = 0;
        pthread_mutex_unlock(&out_mu);
        struct timespec ts = {0, 100 * 1000 * 1000};
        while (nanosleep(&ts, &ts) && errno == EINTR) {
        }
        pthread_mutex_lock(&out_mu);
        /* a failed write leaves the bytes for the next write, which reports it */
        if (out_len) drain_locked();
        pthread_mutex_unlock(&out_mu);
    }
    return NULL;
}

/* A thread that never takes the stop signals: only the program's thread does (6.5). */
static int helper_thread(void *(*f)(void *)) {
    sigset_t set, old;
    sigemptyset(&set);
    sigaddset(&set, SIGINT);
    sigaddset(&set, SIGTERM);
    sigaddset(&set, SIGHUP);
    sigaddset(&set, SIGQUIT);
    pthread_sigmask(SIG_BLOCK, &set, &old);
    pthread_t t;
    int r = pthread_create(&t, NULL, f, NULL);
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    if (!r) pthread_detach(t);
    return r == 0;
}

/* A failed write's IOError; what it couldn't write goes with it (6.5). */
static int out_raise(int e) {
    if (!e) return 0;
    if (e == EPIPE) broken_pipe();
    pthread_mutex_lock(&out_mu);
    out_len = 0;
    pthread_mutex_unlock(&out_mu);
    return v2_fail("IOError", "cannot write to stdout: %s", v2_strerror(e));
}

/* What a compiled block or an `extern` function left in its own stdout buffer goes before V2's
 * next write (16.7): the runtime that carries the program writes it (23.6). */
static int native_first(void) {
    return V2_CARRY ? v2_carried_flush_native() : 0;
}

int v2_out(const char *p, size_t n) {
    if (out_tty < 0) out_tty = isatty(1);
    int ne = native_first();
    if (ne) return out_raise(ne);
    pthread_mutex_lock(&out_mu);
    if (out_len + n + 1 > out_cap) {
        size_t cap = out_cap ? out_cap : OUT_CAP;
        while (cap < out_len + n + 1) cap *= 2;
        out_buf = v2_realloc(out_buf, cap);
        out_cap = cap;
    }
    memcpy(out_buf + out_len, p, n);
    out_len += n;
    if (!out_tty && out_len < OUT_CAP && now() - last_flush < 0.1) {
        if (!flusher_up) flusher_up = helper_thread(flusher) ? 1 : -1;
        flusher_wake = 1;
        pthread_cond_signal(&out_cv);
        pthread_mutex_unlock(&out_mu);
        return 0;
    }
    int e = drain_locked();
    last_flush = now();
    pthread_mutex_unlock(&out_mu);
    return out_raise(e);
}

/* p, and what is held before it, written now: input()'s prompt. */
int v2_out_now(const char *p, size_t n) {
    int ne = native_first();
    if (ne) return out_raise(ne);
    pthread_mutex_lock(&out_mu);
    if (out_len + n + 1 > out_cap) {
        size_t cap = out_cap ? out_cap : OUT_CAP;
        while (cap < out_len + n + 1) cap *= 2;
        out_buf = v2_realloc(out_buf, cap);
        out_cap = cap;
    }
    memcpy(out_buf + out_len, p, n);
    out_len += n;
    int e = drain_locked();
    last_flush = now();
    pthread_mutex_unlock(&out_mu);
    return out_raise(e);
}

/* Write what is held: 0, or the errno (it stays held). */
static int held_flush(void) {
    pthread_mutex_lock(&out_mu);
    int e = out_len ? drain_locked() : 0;
    last_flush = now();
    pthread_mutex_unlock(&out_mu);
    return e;
}

/* The same after what native code buffered (16.7). */
static int out_flush(void) {
    int ne = native_first();
    return ne ? ne : held_flush();
}

/* The interrupt path of the runtime that carries the program (6.5), from its thread: what is
 * held goes out, under the lock, so no other writer has it half written. */
void v2_out_held(void) {
    pthread_mutex_lock(&out_mu);
    if (out_len) drain_locked();
    pthread_mutex_unlock(&out_mu);
}

/* parallel (5.15): out_mu held while the copies are made, so the flusher thread isn't holding
 * it in one; a copy drops what the program still holds. */
void v2_out_fork_lock(int lock) {
    if (lock) pthread_mutex_lock(&out_mu);
    else pthread_mutex_unlock(&out_mu);
}
void v2_out_drop(void) {
    pthread_mutex_lock(&out_mu);
    out_len = 0;
    pthread_mutex_unlock(&out_mu);
}

/* A flush on the way (before input, a program, stderr text): a reader that went away stops the
 * run, as at a print; another failure waits for the next write or the end of the run. */
int v2_out_flush(void) {
    int e = out_flush();
    if (e == EPIPE) broken_pipe();
    return e;
}

/* Before a call of the runtime that carries the program (23.6): only what V2 printed, as the
 * run's `flush_pending` before a native call; what native code buffered waits for V2's next
 * write, as in the run (16.7). */
int v2_out_flush_held(void) {
    int e = held_flush();
    if (e == EPIPE) broken_pipe();
    return e;
}

int v2_errout(const char *p, size_t n) {
    V2_STOP_POINT();
    v2_out_flush();
    if (!n) return 0;
    int e = v2_write_all(2, p, n);
    if (e == EPIPE) broken_pipe();
    if (e) return e;
    last_byte = last_err_byte = (unsigned char)p[n - 1];
    return 0;
}

static int same_stream(void) {
    struct stat a, b;
    return fstat(1, &a) == 0 && fstat(2, &b) == 0 && a.st_dev == b.st_dev && a.st_ino == b.st_ino;
}

int v2_same_stream(void) { return same_stream(); }

/* V2's own text for stderr (a report, a note): a write that fails is ignored, as v2's stderr!
 * ignores it; only the program's own stderr text ends the run when its reader went away. */
void v2_report_text(const char *p, size_t n) {
    V2_STOP_POINT();
    if (!n) return;
    v2_write_all(2, p, n);
    last_byte = last_err_byte = (unsigned char)p[n - 1];
}

/* Before a report of V2's own: a line break when the program left its line unfinished (2.4). */
void v2_start_line(void) {
    int any = last_byte && last_byte != '\n', err = last_err_byte && last_err_byte != '\n';
    if ((any || err) && (same_stream() ? any : err)) v2_report_text("\n", 1);
}

/* The end of the run's output (6.5): what can't be written is reported, before an uncaught
 * error; a run that would have exited 0 exits 1, or 141 when stdout's reader went away. */
static int ended, end_lost, end_broken;

static void end_output(void) {
    if (ended) return;
    ended = 1;
    int e = out_flush();
    if (e == EPIPE) end_broken = 1;
    else if (e) {
        end_lost = 1;
        v2_start_line();
        char msg[256];
        int n = snprintf(msg, sizeof msg, "v2: cannot write to stdout: %s\n", v2_strerror(e));
        v2_report_text(msg, (size_t)n);
    }
}

/* How the end of the output went: 1 it lost output (reported), 2 stdout's reader went away. */
int v2_out_ended(void) {
    return end_lost | end_broken << 1;
}

extern int v2_in_copy;
_Noreturn void v2_copy_exit(int code);

_Noreturn void v2_exit(int code) {
    /* exit() in a copy parallel made: the program decides (5.15) */
    if (v2_in_copy) v2_copy_exit(code);
    end_output();
    if (code == 0 && end_broken) code = 141;
    else if (code == 0 && end_lost) code = 1;
    /* The runtime that carries the program ends its languages, then the process (23.6). */
    if (V2_CARRY) v2_carried_exit(code);
    exit(code);
}

/* -- arguments, the run ------------------------------------------------------------------------- */

int g_argc;
char **g_argv;
static Str *exe_dir;
const char *v2_program_dir;

/* Text that may not be UTF-8, with U+FFFD for each bad sequence (lossy, as Rust decodes). */
/* Text as Rust's String::from_utf8_lossy makes it: each maximal invalid part (a lead byte and
 * the continuation bytes it allows, cut short) one U+FFFD. */
Str *v2_lossy(const char *s, size_t n) {
    Buf b = {0};
    size_t i = 0;
    while (i < n) {
        unsigned char c = (unsigned char)s[i];
        if (c < 0x80) {
            size_t j = i;
            while (j < n && (unsigned char)s[j] < 0x80) j++;
            v2_buf_add(&b, s + i, j - i);
            i = j;
            continue;
        }
        size_t w = 0;
        unsigned char lo = 0x80, hi = 0xBF;
        if (c >= 0xC2 && c <= 0xDF) w = 2;
        else if (c >= 0xE0 && c <= 0xEF) {
            w = 3;
            if (c == 0xE0) lo = 0xA0;
            if (c == 0xED) hi = 0x9F;
        } else if (c >= 0xF0 && c <= 0xF4) {
            w = 4;
            if (c == 0xF0) lo = 0x90;
            if (c == 0xF4) hi = 0x8F;
        }
        size_t k = 1;
        if (w && i + 1 < n && (unsigned char)s[i + 1] >= lo && (unsigned char)s[i + 1] <= hi) {
            k = 2;
            while (k < w && i + k < n && ((unsigned char)s[i + k] & 0xC0) == 0x80) k++;
        }
        if (w && k == w) v2_buf_add(&b, s + i, w);
        else v2_buf_str(&b, "\xEF\xBF\xBD");
        i += k;
    }
    return v2_buf_take(&b);
}

/* -- modules (6.4) ----------------------------------------------------------------------------- */

enum { MOD_NEW, MOD_RUNNING, MOD_DONE, MOD_FAILED };
static int *mod_state;
static V *mod_ns;
static Err **mod_err;
static int *import_stack, import_depth;

V v2_namespace(Frame *f) {
    Dict *d = v2_dict_new();
    for (int i = 0; i < f->l->n; i++) {
        if (f->s[i].t == T_EMPTY || f->l->names[i]->p[0] == '_') continue;
        f->l->names[i]->h.rc++;
        V v = f->s[i];
        v2_inc(v);
        v2_dict_set(d, f->l->names[i], v);
    }
    return v2_obj(T_DICT, d);
}

void v2_note_once(int site, const char *text) {
    static unsigned char *noted;
    static int nnoted;
    if (site >= nnoted) {
        int n = site + 64;
        noted = v2_realloc(noted, (size_t)n);
        memset(noted + nnoted, 0, (size_t)(n - nnoted));
        nnoted = n;
    }
    if (noted[site]) return;
    noted[site] = 1;
    v2_out_flush();
    v2_start_line();
    v2_report_text(text, strlen(text));
    v2_report_text("\n", 1);
}

int v2_import(int k, int site, V *out) {
    const ModuleDef *m = &v2_prog->modules[k];
    switch (mod_state[k]) {
    case MOD_DONE:
        v2_put(out, mod_ns[k]);
        v2_inc(*out);
        return 0;
    case MOD_FAILED:
        /* A module's top level never runs twice: the same error again, with its place. */
        mod_err[k]->h.rc++;
        v2_set_error(mod_err[k]);
        return 1;
    case MOD_RUNNING: {
        int first = 0;
        while (first < import_depth && import_stack[first] != k) first++;
        Buf b = {0};
        for (int i = first; i < import_depth; i++) {
            v2_buf_str(&b, v2_prog->modules[import_stack[i]].shown->p);
            v2_buf_str(&b, " -> ");
        }
        v2_buf_str(&b, m->shown->p);
        v2_fail("ImportError", "circular import: %s", b.p);
        free(b.p);
        return v2_raise(site);
    }
    }
    if (m->failed) {
        m->run(NULL);
        v2_raise(site);
        mod_state[k] = MOD_FAILED;
        mod_err[k] = v2_err;
        v2_err->h.rc++;
        return 1;
    }
    if (v2_ncalls >= 10000) return v2_fail_at(site, "RecursionError", "maximum call depth (10000) exceeded");
    mod_state[k] = MOD_RUNNING;
    import_stack[import_depth++] = k;
    v2_enter(NULL, site);
    V ns = V2_NULLV;
    int r = m->run(&ns);
    v2_end_call();
    import_depth--;
    if (r) {
        mod_state[k] = MOD_FAILED;
        mod_err[k] = v2_err;
        v2_err->h.rc++;
        return 1;
    }
    mod_state[k] = MOD_DONE;
    mod_ns[k] = ns;
    v2_put(out, ns);
    v2_inc(*out);
    return 0;
}

int v2_run_entry(void) {
    int n = v2_prog->nmodules;
    mod_state = calloc((size_t)n, sizeof(int));
    mod_ns = calloc((size_t)n, sizeof(V));
    mod_err = calloc((size_t)n, sizeof(Err *));
    import_stack = calloc((size_t)n + 1, sizeof(int));
    mod_state[0] = MOD_RUNNING;
    import_stack[import_depth++] = 0;
    int r = v2_prog->modules[0].run(NULL);
    /* Program output comes before the error that ended it (5.10). */
    end_output();
    if (r) {
        v2_start_line();
        v2_report(v2_err);
        /* No usable language is exit 3 (6.5, 19.1). */
        return strcmp(v2_err->kind->p, "LangNotFoundError") ? 1 : 3;
    }
    return 0;
}

/* The program's thread: its stack's top and how much of it calls may use (5.9's guard). */
char *v2_stack_base;
size_t v2_stack_limit, v2_stack_size;

/* The stop signals (6.5): only the program's thread takes them, as only v2's interpreter thread
 * does, so a program can't run on past one while another thread handles it (exec's program just
 * killed, say). */
static void stop_signals(int how) {
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGINT);
    sigaddset(&set, SIGTERM);
    sigaddset(&set, SIGHUP);
    sigaddset(&set, SIGQUIT);
    pthread_sigmask(how, &set, NULL);
}

/* How much of the main thread's stack the program may use when no thread of its own could start
   (a memory limit, ulimit -v): half the address space still free (the heap needs the rest), at
   most `most` and within the stack's own limit, in whole MiB (so programs of slightly different
   sizes stop at the same depth), else 256 KiB. */
static size_t main_stack_room(size_t most) {
    struct rlimit rl;
    if (getrlimit(RLIMIT_STACK, &rl) == 0 && rl.rlim_cur != RLIM_INFINITY && rl.rlim_cur < most + ((size_t)256 << 10))
        most = rl.rlim_cur > ((size_t)512 << 10) ? rl.rlim_cur - ((size_t)256 << 10) : ((size_t)256 << 10);
    size_t lo = 0, hi = most * 2;
    while (hi - lo > 4096) {
        size_t mid = lo + (hi - lo) / 2;
        void *p = mmap(NULL, mid, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
        if (p == MAP_FAILED) {
            hi = mid;
        } else {
            munmap(p, mid);
            lo = mid;
        }
    }
    size_t room = lo / 2 < most ? lo / 2 : most;
    room &= ~(((size_t)1 << 20) - 1);
    return room ? room : (size_t)256 << 10;
}

/* The pages of `n` bytes of stack below here, touched: a memory limit counts them from now on, so
   the heap can't take the room a deep recursion grows into (it would end by SIGSEGV). */
__attribute__((noinline)) static void touch_stack(size_t n) {
    volatile char *p = __builtin_alloca(n);
    for (size_t i = 0; i < n; i += 4096)
        p[i] = 0;
}

static void *thread_main(void *code) {
    stop_signals(SIG_UNBLOCK);
    /* the frame's own address: a local's may be elsewhere (ASan's fake stacks) */
    v2_stack_base = __builtin_frame_address(0);
    *(int *)code = v2_run_entry();
    return NULL;
}

/* Ctrl+C and the other stops (6.5): what was printed and held goes out, nothing else is
 * printed, and the program ends by the signal, which a shell shows as 128 + its number. */
extern volatile pid_t v2_exec_group;

static double since(const struct timespec *t0) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)(t.tv_sec - t0->tv_sec) + (double)(t.tv_nsec - t0->tv_nsec) / 1e9;
}

void v2_kill_session(pid_t sid);

/* The settings of stdin, stdout and stderr that were terminals when the program started, which
 * the stop path puts back (6.5). */
static struct termios term_saved[3];
static int term_has[3];
int v2_echo_is_off(void);

/* On the stop path, after the output (6.5): the terminal gets the settings it started with (echo
 * that input(echo: false) turned off), when stdout is one or the program changed it, and the
 * cursor is shown on stdout and stderr where they are the foreground terminal (once for one
 * device). */
static void restore_terminal(void) {
    if (!isatty(1) && !v2_echo_is_off()) return;
    signal(SIGTTOU, SIG_IGN);
    for (int fd = 0; fd < 3; fd++)
        if (term_has[fd] && tcgetpgrp(fd) == getpgrp()) tcsetattr(fd, TCSANOW, &term_saved[fd]);
    struct stat shown;
    int any = 0;
    for (int fd = 1; fd < 3; fd++) {
        struct stat st;
        int dev = fstat(fd, &st) == 0;
        if (!isatty(fd) || tcgetpgrp(fd) != getpgrp()) continue;
        if (any && dev && st.st_dev == shown.st_dev && st.st_ino == shown.st_ino) continue;
        ssize_t w = write(fd, "\x1b[?25h", 6);
        (void)w;
        if (dev) {
            shown = st;
            any = 1;
        }
    }
}

static void stop(int sig) {
    /* A program exec runs goes with V2, its whole session. */
    pid_t g = v2_exec_group;
    if (g > 0) {
        if (kill(-g, SIGKILL) == -1) kill(g, SIGKILL);
        v2_kill_session(g);
    }
    /* What is held goes out under the output lock, so no other writer has it half written; all
     * of it within half a second, as v2's interrupt path waits at most that long for a reader
     * that stopped reading (this thread may be the one stopped inside a write, holding it). */
    struct timespec t0;
    clock_gettime(CLOCK_MONOTONIC, &t0);
    int locked = 0;
    while (!(locked = pthread_mutex_trylock(&out_mu) == 0) && since(&t0) < 0.5) {
        struct timespec ts = {0, 10 * 1000 * 1000};
        nanosleep(&ts, NULL);
    }
    if (locked) {
        size_t n = out_buf ? out_len : 0, done = 0;
        while (done < n) {
            int left = (int)((0.5 - since(&t0)) * 1000);
            struct pollfd pf = {1, POLLOUT, 0};
            if (left <= 0 || poll(&pf, 1, left) <= 0) break;
            size_t k = n - done < 4096 ? n - done : 4096;
            ssize_t w = write(1, out_buf + done, k);
            if (w < 0 && errno == EINTR) continue;
            if (w <= 0) break;
            done += (size_t)w;
        }
        out_len = 0;
    }
    restore_terminal();
    /* Ended by the signal itself, which a shell shows as 128 + its number; SIGQUIT without a
     * core file. */
    if (sig == SIGQUIT) {
        struct rlimit none = {0, 0};
        setrlimit(RLIMIT_CORE, &none);
    }
    signal(sig, SIG_DFL);
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, sig);
    pthread_sigmask(SIG_UNBLOCK, &set, NULL);
    raise(sig);
}

/* The program's tables and arguments, and the builtins' frame: one function value per builtin. */
void v2_setup(int argc, char **argv, const Program *p) {
    v2_prog = p;
    v2_dict_setup();
    last_flush = now();
    g_argc = argc;
    g_argv = argv;
    v2_builtins = v2_frame(p->builtin_layout, NULL);
    for (int i = 0; i < p->nbuiltins; i++) {
        Func *f = v2_alloc(sizeof(Func));
        f->h = (Obj){V2_IMMORTAL, T_FUNC, 0, 0, 0};
        f->fn = NULL;
        f->env = NULL;
        f->bi = &p->builtins[i];
        V v = v2_obj(T_FUNC, f);
        v2_decl(v2_builtins, (uint32_t)i, &v, 0);
    }
    v2_builtins->h.rc = V2_IMMORTAL;
}

int v2_main(int argc, char **argv, const Program *p) {
    /* A standard stream closed when the program starts reads and writes /dev/null, as Rust's
     * runtime makes it, so no file the program opens takes its number. */
    for (int fd = 0; fd < 3; fd++)
        if (fcntl(fd, F_GETFD) == -1 && errno == EBADF && open("/dev/null", O_RDWR) != fd) break;
    for (int fd = 0; fd < 3; fd++) term_has[fd] = isatty(fd) && tcgetattr(fd, &term_saved[fd]) == 0;
    v2_setup(argc, argv, p);
    signal(SIGPIPE, SIG_IGN);
    /* A write past the file size limit fails with EFBIG, as in v2, instead of ending the run. */
    signal(SIGXFSZ, SIG_IGN);
    void v2_catch_tstp(void);
    v2_catch_tstp();
    /* A stop ignored when the program starts (nohup) stays ignored. */
    int stops[] = {SIGINT, SIGTERM, SIGHUP, SIGQUIT};
    for (int i = 0; i < 4; i++) {
        struct sigaction old;
        if (sigaction(stops[i], NULL, &old) == 0 && old.sa_handler == SIG_IGN) continue;
        signal(stops[i], stop);
    }
    /* The program runs on a thread with a big stack, as V2's interpreter thread does (1.3). */
    int code = 0;
    pthread_attr_t attr;
    pthread_t t;
    pthread_attr_init(&attr);
    size_t sizes[] = {(size_t)256 << 20, (size_t)64 << 20, (size_t)16 << 20};
    int started = 0;
    stop_signals(SIG_BLOCK);
    for (int i = 0; i < 3 && !started; i++) {
        v2_stack_size = sizes[i];
        v2_stack_limit = sizes[i] / 8 * 7;
        pthread_attr_setstacksize(&attr, sizes[i]);
        if (pthread_create(&t, &attr, thread_main, &code) == 0) {
            started = 1;
            pthread_join(t, NULL);
        }
    }
    if (!started) {
        /* The main thread's own stack: as much as `main_stack_room` allows, touched now, with the
           guard (5.9) inside it. */
        size_t room = main_stack_room((size_t)8 << 20);
        touch_stack(room);
        v2_stack_size = room;
        v2_stack_limit = room / 8 * 7;
        thread_main(&code);
    }
    v2_exit(code);
}

/* -- argument helpers --------------------------------------------------------------------------- */

static int str_arg(V v, const char *f, const char *param, Str **out) {
    if (V2_HANDLE(v)) return v2_str_handle_fail(f, param);
    if (v.t != T_STR) return v2_fail("TypeError", "%s() argument '%s' must be a str, got %s", f, param, v2_type_name(v));
    *out = (Str *)v.o;
    return 0;
}

static int bool_arg(V v, const char *f, const char *param, int *out) {
    if (v.t != T_BOOL) return v2_fail("TypeError", "%s() argument '%s' must be a bool, got %s", f, param, v2_type_name(v));
    *out = (int)v.i;
    return 0;
}

static int int_arg(V v, const char *f, const char *param, int64_t *out) {
    if (v.t != T_INT) return v2_fail("TypeError", "%s() argument '%s' must be an int, got %s", f, param, v2_type_name(v));
    *out = v.i;
    return 0;
}

/* -- builtins (5.10) ---------------------------------------------------------------------------- */

int v2_not_built(V *a, int site, V *out) {
    (void)a;
    (void)site;
    (void)out;
    return v2_fail("Error", "this builtin isn't in built programs yet (v2 build, ROADMAP Phase 8)");
}

int v2b_print(V *a, int site, V *out) {
    Str *sep, *end;
    int on_stderr;
    if (str_arg(a[1], "print", "sep", &sep) || str_arg(a[2], "print", "end", &end) || bool_arg(a[3], "print", "stderr", &on_stderr)) return 1;
    List *values = (List *)a[0].o;
    Buf b = {0};
    for (size_t i = 0; i < values->len; i++) {
        if (i) v2_buf_add(&b, sep->p, sep->len);
        V v = values->items[i];
        if (v.t == T_STR) v2_buf_add(&b, ((Str *)v.o)->p, ((Str *)v.o)->len);
        else if (v.t == T_INT) v2_buf_int(&b, v.i);
        else if (v2_repr(&b, v, 0, site)) {
            free(b.p);
            return 1;
        }
    }
    v2_buf_add(&b, end->p, end->len);
    int e = 0, r = 0;
    if (on_stderr) e = v2_errout(b.p, b.len);
    else r = v2_out(b.p, b.len);
    free(b.p);
    if (r) return 1;
    if (e) return v2_fail("IOError", "cannot write to stderr: %s", v2_strerror(e));
    v2_put(out, V2_NULLV);
    return 0;
}

int v2b_error(V *a, int site, V *out) {
    (void)site;
    Str *kind, *msg;
    if (str_arg(a[0], "error", "type", &kind)) return 1;
    if (!kind->len) return v2_fail("ValueError", "error() argument 'type' must not be empty");
    if (a[1].t == T_NULL)
        {
            Buf m = {0};
            v2_buf_str(&m, "error() needs a type and a message, as in error(\"ValueError\", \"");
            v2_buf_add(&m, kind->p, kind->len);
            v2_buf_str(&m, "\"); throw \"");
            v2_buf_add(&m, kind->p, kind->len);
            v2_buf_str(&m, "\" throws a plain Error");
            return v2_fail_str("ArityError", v2_buf_take(&m));
        }
    if (str_arg(a[1], "error", "message", &msg)) return 1;
    kind->h.rc++;
    msg->h.rc++;
    v2_inc(a[2]);
    v2_put(out, v2_obj(T_ERROR, v2_error_new(kind, msg, a[2])));
    return 0;
}

int v2b_len(V *a, int site, V *out) {
    V x = a[0];
    if (V2_HANDLE(x)) return v2_foreign_len(x, site, out);
    switch (x.t) {
    case T_STR: v2_put(out, v2_int(v2_str_chars((Str *)x.o))); return 0;
    case T_BYTES: v2_put(out, v2_int((int64_t)((Bytes *)x.o)->len)); return 0;
    case T_LIST: v2_put(out, v2_int((int64_t)((List *)x.o)->len)); return 0;
    case T_DICT: v2_put(out, v2_int((int64_t)((Dict *)x.o)->n)); return 0;
    }
    return v2_fail("TypeError", "len() needs a str, bytes, list or dict, got %s", v2_type_name(x));
}

int v2b_type(V *a, int site, V *out) {
    (void)site;
    v2_put(out, v2_str(v2_str_cstr(v2_type_name(a[0]))));
    return 0;
}

int v2b_str(V *a, int site, V *out) {
    v2_inc(a[0]);
    V x = a[0];
    return v2_str_of(&x, site, out);
}

int v2b_bool(V *a, int site, V *out) {
    (void)site;
    v2_put(out, v2_bool(v2_truthy(a[0])));
    return 0;
}

/* A ValueError whose message holds the text as it is, NULs too. */
void v2_number_hint(const char *p, size_t n, int is_int);

static int quoted_fail(const char *before, Str *s, const char *after) {
    Buf b = {0};
    v2_buf_str(&b, before);
    v2_buf_add(&b, s->p, s->len);
    v2_buf_str(&b, after);
    return v2_fail_str("ValueError", v2_buf_take(&b));
}

static int null_number(const char *f) {
    return v2_fail_hint("TypeError", "input() gives null when the input has ended, and a function without return gives null: check for null first",
                        "%s() can't convert null", f);
}

static int is_ws(unsigned char c) { return c == ' ' || (c >= 9 && c <= 13); }

/* Rust's str::trim (Unicode whitespace; the ASCII ones and the common others). */
static void trim(const char *p, size_t n, const char **tp, size_t *tn) {
    size_t a = 0, b = n;
    for (;;) {
        if (a < b && is_ws((unsigned char)p[a])) { a++; continue; }
        if (a + 1 < b && (unsigned char)p[a] == 0xC2 && ((unsigned char)p[a + 1] == 0x85 || (unsigned char)p[a + 1] == 0xA0)) { a += 2; continue; }
        if (a + 2 < b && (unsigned char)p[a] == 0xE2 && (unsigned char)p[a + 1] == 0x80 &&
            (((unsigned char)p[a + 2] >= 0x80 && (unsigned char)p[a + 2] <= 0x8A) || (unsigned char)p[a + 2] == 0xA8 || (unsigned char)p[a + 2] == 0xA9 || (unsigned char)p[a + 2] == 0xAF)) { a += 3; continue; }
        if (a + 2 < b && (unsigned char)p[a] == 0xE3 && (unsigned char)p[a + 1] == 0x80 && (unsigned char)p[a + 2] == 0x80) { a += 3; continue; }
        if (a + 2 < b && (((unsigned char)p[a] == 0xE1 && (unsigned char)p[a + 1] == 0x9A && (unsigned char)p[a + 2] == 0x80) ||
                          ((unsigned char)p[a] == 0xE2 && (unsigned char)p[a + 1] == 0x81 && (unsigned char)p[a + 2] == 0x9F))) { a += 3; continue; }
        break;
    }
    for (;;) {
        if (b > a && is_ws((unsigned char)p[b - 1])) { b--; continue; }
        if (b >= a + 2 && (unsigned char)p[b - 2] == 0xC2 && ((unsigned char)p[b - 1] == 0x85 || (unsigned char)p[b - 1] == 0xA0)) { b -= 2; continue; }
        if (b >= a + 3 && (unsigned char)p[b - 3] == 0xE2 && (unsigned char)p[b - 2] == 0x80 &&
            (((unsigned char)p[b - 1] >= 0x80 && (unsigned char)p[b - 1] <= 0x8A) || (unsigned char)p[b - 1] == 0xA8 || (unsigned char)p[b - 1] == 0xA9 || (unsigned char)p[b - 1] == 0xAF)) { b -= 3; continue; }
        if (b >= a + 3 && (unsigned char)p[b - 3] == 0xE3 && (unsigned char)p[b - 2] == 0x80 && (unsigned char)p[b - 1] == 0x80) { b -= 3; continue; }
        if (b >= a + 3 && (((unsigned char)p[b - 3] == 0xE1 && (unsigned char)p[b - 2] == 0x9A && (unsigned char)p[b - 1] == 0x80) ||
                           ((unsigned char)p[b - 3] == 0xE2 && (unsigned char)p[b - 2] == 0x81 && (unsigned char)p[b - 1] == 0x9F))) { b -= 3; continue; }
        break;
    }
    *tp = p + a;
    *tn = b - a;
}

int v2b_int(V *a, int site, V *out) {
    (void)site;
    V x = a[0];
    switch (x.t) {
    case T_INT: v2_put(out, x); return 0;
    case T_BOOL: v2_put(out, v2_int(x.i)); return 0;
    case T_FLOAT: {
        double t = trunc(x.f);
        if (!isfinite(x.f) || !(t >= -9223372036854775808.0 && t < 9223372036854775808.0)) {
            Buf b = {0};
            v2_float_text(&b, x.f);
            v2_fail("ValueError", "cannot convert %s to int", b.p);
            free(b.p);
            return 1;
        }
        v2_put(out, v2_int((int64_t)t));
        return 0;
    }
    case T_STR: {
        Str *s = (Str *)x.o;
        const char *t;
        size_t n;
        trim(s->p, s->len, &t, &n);
        size_t i = n && (t[0] == '+' || t[0] == '-') ? 1 : 0;
        int ok = i < n;
        for (size_t k = i; k < n && ok; k++) ok = t[k] >= '0' && t[k] <= '9';
        if (!ok) {
            quoted_fail("invalid int: '", s, "'");
            v2_number_hint(t, n, 1);
            return 1;
        }
        int neg = t[0] == '-';
        uint64_t m = 0, limit = neg ? (uint64_t)INT64_MAX + 1 : (uint64_t)INT64_MAX;
        for (size_t k = i; k < n; k++) {
            uint64_t d = (uint64_t)(t[k] - '0');
            if (m > (limit - d) / 10) return quoted_fail("int out of range: '", s, "'");
            m = m * 10 + d;
        }
        v2_put(out, v2_int(neg ? (int64_t)(0 - m) : (int64_t)m));
        return 0;
    }
    case T_NULL: return null_number("int");
    }
    if (V2_HANDLE(x)) return v2_number_fail(x, 1, "int() can't convert handle");
    return v2_fail("TypeError", "int() can't convert %s", v2_type_name(x));
}

/* Rust's f64::from_str: decimal, an exponent, inf, infinity and nan in any case, a sign. */
int v2_parse_f64(const char *t, size_t n, double *x) {
    char buf[512];
    if (n == 0 || memchr(t, 0, n)) return 0;
    char *s = n < sizeof buf ? buf : v2_alloc(n + 1);
    memcpy(s, t, n);
    s[n] = 0;
    size_t i = s[0] == '+' || s[0] == '-' ? 1 : 0;
    int ok = 0;
    const char *r = s + i;
    if (!strcasecmp(r, "inf") || !strcasecmp(r, "infinity")) {
        *x = s[0] == '-' ? -INFINITY : INFINITY;
        ok = 1;
    } else if (!strcasecmp(r, "nan")) {
        *x = s[0] == '-' ? -NAN : NAN;
        ok = 1;
    } else {
        /* digits, an optional point and digits (at least one digit in all), an optional exponent */
        size_t k = i, digits = 0;
        while (s[k] >= '0' && s[k] <= '9') { k++; digits++; }
        if (s[k] == '.') {
            k++;
            while (s[k] >= '0' && s[k] <= '9') { k++; digits++; }
        }
        if (digits && (s[k] == 'e' || s[k] == 'E')) {
            size_t e = k + 1;
            if (s[e] == '+' || s[e] == '-') e++;
            if (s[e] >= '0' && s[e] <= '9') {
                while (s[e] >= '0' && s[e] <= '9') e++;
                k = e;
            } else {
                k = (size_t)-1;
            }
        }
        if (digits && k == n) {
            *x = strtod(s, NULL);
            ok = 1;
        }
    }
    if (s != buf) free(s);
    return ok;
}

int v2b_float(V *a, int site, V *out) {
    (void)site;
    V x = a[0];
    switch (x.t) {
    case T_FLOAT: v2_put(out, x); return 0;
    case T_INT: v2_put(out, v2_float((double)x.i)); return 0;
    case T_BOOL: v2_put(out, v2_float((double)x.i)); return 0;
    case T_STR: {
        Str *s = (Str *)x.o;
        const char *t;
        size_t n;
        double d;
        trim(s->p, s->len, &t, &n);
        if (!v2_parse_f64(t, n, &d)) {
            quoted_fail("invalid float: '", s, "'");
            v2_number_hint(t, n, 0);
            return 1;
        }
        v2_put(out, v2_float(d));
        return 0;
    }
    case T_NULL: return null_number("float");
    }
    if (V2_HANDLE(x)) return v2_number_fail(x, 0, "float() can't convert handle");
    return v2_fail("TypeError", "float() can't convert %s", v2_type_name(x));
}

int v2_range_bounds(V *g, int n, int site, int64_t *start, int64_t *step, uint64_t *count) {
    (void)site;
    V s = v2_int(0), e, st = v2_int(1);
    if (n == 0) return v2_fail("ArityError", "range() missing required argument 'end'");
    if (n == 1) e = g[0];
    else if (n == 2) { s = g[0]; e = g[1]; }
    else if (n == 3) { s = g[0]; e = g[1]; st = g[2]; }
    else return v2_fail("ArityError", "range() takes 3 positional arguments but %d were given", n);
    int64_t a, b, c;
    if (int_arg(s, "range", "start", &a) || int_arg(e, "range", "end", &b) || int_arg(st, "range", "step", &c)) return 1;
    if (c == 0) return v2_fail("ValueError", "range() step must not be zero");
    __int128 span = (__int128)b - a;
    __int128 cnt = 0;
    if (span != 0 && ((span > 0) == (c > 0))) {
        __int128 as = span < 0 ? -span : span, cs = c < 0 ? -(__int128)c : c;
        cnt = (as + cs - 1) / cs;
    }
    *start = a;
    *step = c;
    *count = (uint64_t)cnt;
    return 0;
}

int v2b_range(V *a, int site, V *out) {
    List *given = (List *)a[0].o;
    int64_t start, step;
    uint64_t count;
    if (v2_range_bounds(given->items, (int)given->len, site, &start, &step, &count)) return 1;
    if (count > 100000000ULL)
        return v2_fail_hint("ValueError", "for a long loop, write for i in 0..n, which makes no list", "range too large: a list of %llu items (100000000 at most)", (unsigned long long)count);
    List *l = v2_list_try((size_t)count);
    if (!l) return v2_fail("ValueError", "range too large");
    __int128 i = start;
    for (uint64_t k = 0; k < count; k++) {
        l->items[l->len++] = v2_int((int64_t)i);
        i += step;
    }
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2b_args(V *a, int site, V *out) {
    (void)a;
    (void)site;
    List *l = v2_list_new(g_argc > 1 ? (size_t)(g_argc - 1) : 0);
    for (int i = 1; i < g_argc; i++) v2_list_push(l, v2_str(v2_lossy(g_argv[i], strlen(g_argv[i]))));
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2b_exit(V *a, int site, V *out) {
    (void)site;
    (void)out;
    int64_t code;
    if (int_arg(a[0], "exit", "code", &code)) return 1;
    if (code < INT32_MIN || code > INT32_MAX)
        return v2_fail_hint("ValueError", "exit() takes a code from -2147483648 to 2147483647, and a shell sees only 0-255: use those for a code a shell checks",
                            "exit code %lld is out of range", (long long)code);
    v2_exit((int)code);
}

int v2b_assert(V *a, int site, V *out) {
    (void)site;
    Str *msg;
    if (str_arg(a[1], "assert", "message", &msg)) return 1;
    if (v2_truthy(a[0])) {
        v2_put(out, V2_NULLV);
        return 0;
    }
    msg->h.rc++;
    return v2_fail_str("AssertionError", msg);
}

int v2b_env(V *a, int site, V *out) {
    (void)site;
    Str *name;
    if (str_arg(a[0], "env", "name", &name)) return 1;
    if (memchr(name->p, 0, name->len)) {
        Buf q = {0};
        v2_quoted(&q, name->p, name->len);
        int r = v2_fail("ValueError", "invalid environment variable name: %s: a name can't contain a NUL character", q.p);
        free(q.p);
        return r;
    }
    if (!name->len || memchr(name->p, '=', name->len)) return v2_fail("ValueError", "invalid environment variable name: '%s'", name->p);
    const char *v = getenv(name->p);
    if (v) *out = v2_str(v2_lossy(v, strlen(v)));
    else {
        v2_put(out, a[1]);
        v2_inc(*out);
    }
    return 0;
}

int v2b_time(V *a, int site, V *out) {
    (void)a;
    (void)site;
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    v2_put(out, v2_float((double)ts.tv_sec + (double)ts.tv_nsec / 1e9));
    return 0;
}

int v2b_sleep(V *a, int site, V *out) {
    (void)site;
    double secs;
    Buf shown = {0};
    if (a[0].t == T_INT) {
        secs = (double)a[0].i;
        v2_buf_fmt(&shown, "%lld", (long long)a[0].i);
    } else if (a[0].t == T_FLOAT) {
        secs = a[0].f;
        v2_float_text(&shown, secs);
    } else {
        return v2_fail("TypeError", "sleep() argument 'seconds' must be an int or float, got %s", v2_type_name(a[0]));
    }
    int r = 0;
    if (secs < 0.0) r = v2_fail("ValueError", "sleep() argument 'seconds' must not be negative, got %s", shown.p);
    else if (isnan(secs) || secs >= 18446744073709551616.0) r = v2_fail("ValueError", "sleep() argument 'seconds' is out of range: %s", shown.p);
    free(shown.p);
    if (r) return 1;
    v2_out_flush();
    struct timespec ts;
    /* past 2^62 seconds, a wait longer than anything runs (no conversion out of range) */
    double whole = secs < 4611686018427387904.0 ? secs : 4611686018427387904.0;
    ts.tv_sec = (time_t)whole;
    ts.tv_nsec = (long)((whole - (double)ts.tv_sec) * 1e9);
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
    }
    v2_put(out, V2_NULLV);
    return 0;
}

static int extreme(V *a, const char *name, int want, V *out) {
    List *values = (List *)a[0].o;
    V *items = values->items;
    size_t n = values->len;
    if (n == 1 && items[0].t == T_LIST) {
        items = ((List *)items[0].o)->items;
        n = ((List *)values->items[0].o)->len;
    }
    if (!n) return v2_fail("ValueError", "%s() of an empty list", name);
    int k0 = items[0].t == T_STR ? 1 : (items[0].t == T_INT || items[0].t == T_FLOAT) ? 0 : -1;
    for (size_t i = 0; i < n; i++) {
        int k = items[i].t == T_STR ? 1 : (items[i].t == T_INT || items[i].t == T_FLOAT) ? 0 : -1;
        if (k < 0 && V2_HANDLE(items[i])) {
            char py[32], js[32], lua[48];
            snprintf(py, sizeof py, "%s(h)", name);
            snprintf(js, sizeof js, "Math.%s(...h)", name);
            snprintf(lua, sizeof lua, "math.%s(table.unpack(h))", name);
            return v2_handle_fail(items[i], py, js, lua, "%s() needs numbers or strings, got handle", name);
        }
        if (k < 0) return v2_fail("TypeError", "%s() needs numbers or strings, got %s", name, v2_type_name(items[i]));
    }
    for (size_t i = 0; i < n; i++) {
        int k = items[i].t == T_STR ? 1 : 0;
        if (k != k0) return v2_fail("TypeError", "%s() can't compare %s and %s", name, v2_type_name(items[0]), v2_type_name(items[i]));
    }
    V best = items[0];
    for (size_t i = 1; i < n; i++) {
        int c;
        if (v2_order(items[i], best, name, &c)) return 1;
        if (c == want) best = items[i];
    }
    best.konst = 0;
    v2_inc(best);
    v2_put(out, best);
    return 0;
}

int v2b_min(V *a, int site, V *out) {
    (void)site;
    return extreme(a, "min", -1, out);
}

int v2b_max(V *a, int site, V *out) {
    (void)site;
    return extreme(a, "max", 1, out);
}

int v2b_sum(V *a, int site, V *out) {
    if (a[0].t != T_LIST) return v2_fail("TypeError", "sum() argument 'xs' must be a list, got %s", v2_type_name(a[0]));
    List *l = (List *)a[0].o;
    V total = v2_int(0);
    for (size_t i = 0; i < l->len; i++) {
        V x = l->items[i];
        if (x.t != T_INT && x.t != T_FLOAT) return v2_fail("TypeError", "sum() needs a list of numbers, got %s at [%zu]", v2_type_name(x), i);
        V y = x;
        if (v2_binop(OP_ADD, &total, &y, -1, -1, -1, &total)) return 1;
    }
    (void)site;
    v2_put(out, total);
    return 0;
}

int v2b_abs(V *a, int site, V *out) {
    (void)site;
    if (a[0].t == T_INT) {
        if (a[0].i == INT64_MIN) return v2_fail("ValueError", "integer overflow in abs()");
        v2_put(out, v2_int(a[0].i < 0 ? -a[0].i : a[0].i));
        return 0;
    }
    if (a[0].t == T_FLOAT) {
        v2_put(out, v2_float(fabs(a[0].f)));
        return 0;
    }
    return v2_fail("TypeError", "abs() needs an int or float, got %s", v2_type_name(a[0]));
}

/* x to `digits` decimals in whole numbers: 0 when it can't be done exactly here. x = m / 2^s, so the
 * decimal is m * 10^digits / 2^s, a half to even; under 2^53 it and 10^digits are floats, and dividing
 * them gives the float nearest to it. */
static int round_exact(double x, int64_t digits, double *out) {
    double y = fabs(x);
    if (!(y >= 1e-5 && y < 9007199254740992.0) || digits > 22) return 0;
    uint64_t bits;
    memcpy(&bits, &y, 8);
    int s = 1075 - (int)(bits >> 52);
    unsigned __int128 n = (bits & 0xfffffffffffffull) | 1ull << 52, ten = 1;
    for (int64_t i = 0; i < digits; i++) ten *= 10;
    n *= ten;
    if (s) {
        unsigned __int128 half = (unsigned __int128)1 << (s - 1), rest = n & ((half << 1) - 1);
        n = (n >> s) + (rest > half || (rest == half && (n >> s & 1)));
    }
    if (n >= 1ull << 53) return 0;
    *out = copysign((double)(uint64_t)n / (double)ten, x);
    return 1;
}

int v2b_round(V *a, int site, V *out) {
    (void)site;
    int64_t digits;
    if (int_arg(a[1], "round", "digits", &digits)) return 1;
    if (digits < 0) return v2_fail("ValueError", "round() argument 'digits' must be >= 0, got %lld", (long long)digits);
    if (a[0].t == T_INT) {
        v2_put(out, a[0]);
        return 0;
    }
    if (a[0].t != T_FLOAT) return v2_fail("TypeError", "round() argument 'x' must be an int or float, got %s", v2_type_name(a[0]));
    double x = a[0].f;
    if (digits == 0) {
        char buf[512];
        if (isfinite(x)) {
            snprintf(buf, sizeof buf, "%.0f", x);
            char *end;
            errno = 0;
            long long n = strtoll(buf, &end, 10);
            if (!errno && !*end) {
                v2_put(out, v2_int(n));
                return 0;
            }
        }
        Buf b = {0};
        v2_float_text(&b, x);
        v2_fail("ValueError", "cannot convert %s to int", b.p);
        free(b.p);
        return 1;
    }
    if (digits >= 324 || !isfinite(x)) {
        v2_put(out, a[0]);
        return 0;
    }
    double quick;
    if (round_exact(x, digits, &quick)) {
        v2_put(out, v2_float(quick));
        return 0;
    }
    char buf[1024];
    snprintf(buf, sizeof buf, "%.*f", (int)digits, x);
    v2_put(out, v2_float(strtod(buf, NULL)));
    return 0;
}

int v2b_div(V *a, int site, V *out) {
    (void)site;
    int64_t x, y;
    if (int_arg(a[0], "div", "a", &x) || int_arg(a[1], "div", "b", &y)) return 1;
    if (y == 0) return v2_fail("ValueError", "division by zero");
    if (x == INT64_MIN && y == -1) return v2_fail("ValueError", "integer overflow in div()");
    int64_t q = x / y;
    v2_put(out, v2_int(x % y != 0 && ((x < 0) != (y < 0)) ? q - 1 : q));
    return 0;
}

int v2b_to_data(V *a, int site, V *out) {
    if (V2_HANDLE(a[0])) return v2_foreign_to_data(a[0], site, out);
    v2_put(out, a[0]);
    v2_inc(*out);
    return 0;
}

/* script_dir() of the code at `site`: a new reference. */
Str *v2_script_dir_of(int site) {
    if (!exe_dir && v2_program_dir) {
        exe_dir = v2_lossy(v2_program_dir, strlen(v2_program_dir));
        exe_dir->h.rc = V2_IMMORTAL;
    }
    if (!exe_dir) {
        char path[4096];
        ssize_t n = readlink("/proc/self/exe", path, sizeof path - 1);
        if (n <= 0) {
            const char *p = g_argv[0];
            n = (ssize_t)strlen(p);
            if ((size_t)n >= sizeof path) n = sizeof path - 1;
            memcpy(path, p, (size_t)n);
        }
        path[n] = 0;
        char *slash = strrchr(path, '/');
        if (slash && slash != path) *slash = 0;
        else if (slash) slash[1] = 0;
        exe_dir = v2_lossy(path, strlen(path));
        exe_dir->h.rc = V2_IMMORTAL;
    }
    /* An imported file's folder is the program's, then where the file was from the script's
     * (DOCS 15.1): its parts added, a `..` taking one off. */
    Str *rel = v2_prog->files[v2_prog->sites[site].file].dir;
    if (!rel || !rel->len) {
        exe_dir->h.rc++;
        return exe_dir;
    }
    /* A program a run built (INTERNALS 23.5): the file's own folder. */
    if (rel->p[0] == '/') {
        rel->h.rc++;
        return rel;
    }
    Buf b = {0};
    v2_buf_add(&b, exe_dir->p, exe_dir->len);
    const char *p = rel->p, *end = rel->p + rel->len;
    while (p < end) {
        const char *slash = memchr(p, '/', (size_t)(end - p));
        size_t n = slash ? (size_t)(slash - p) : (size_t)(end - p);
        if (n == 2 && p[0] == '.' && p[1] == '.') {
            char *last = b.len > 1 ? memrchr(b.p, '/', b.len) : NULL;
            if (last) b.len = last == b.p ? 1 : (size_t)(last - b.p);
            b.p[b.len] = 0;
        } else {
            if (b.len && b.p[b.len - 1] != '/') v2_buf_add(&b, "/", 1);
            v2_buf_add(&b, p, n);
        }
        p += n + (slash ? 1 : 0);
    }
    return v2_buf_take(&b);
}

int v2b_script_dir(V *a, int site, V *out) {
    (void)a;
    v2_put(out, v2_str(v2_script_dir_of(site)));
    return 0;
}
