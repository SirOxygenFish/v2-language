/* parallel(items, f, workers: null) (DOCS 3.11, INTERNALS 5.15): f over a list's items in forked
 * copies of the program, with the results, the output and the first failure a loop calling f on
 * each item in turn would give, as src/runtime/parallel.rs does. */
#include "bytes.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

void v2_stop_signals(int how, sigset_t *old); /* builtins.c */
size_t v2_stdin_take(size_t most, const uint8_t **p);
int v2_same_stream(void);

/* Set in a copy (v2_exit ends it through v2_copy_exit). */
int v2_in_copy;

#define MAX_DEPTH 1000
enum { DONE, RAISED, EXITED, LOST };
#define HEAD (4 + 1 + 8 * 3)
/* How long a stopped copy gets to end on its own before it is killed (6.5). */
#define STOP_WAIT 0.5

enum { E_NULL, E_FALSE, E_TRUE, E_INT, E_FLOAT, E_STR, E_BYTES, E_LIST, E_DICT, E_ERROR };

/* -- a result as bytes, from a copy to the program that made it ----------------------------- */

/* The path to what can't come back, outermost first: an index, a key, or an error's field
 * (`.data`, `.cause`). */
static struct {
    int64_t i;
    const Str *k;
    const char *field;
} path[MAX_DEPTH + 2];
static const char *bad_type;

static void step(int depth, int64_t i, const Str *k, const char *field) {
    path[depth].i = i;
    path[depth].k = k;
    path[depth].field = field;
}

/* 0; 1 a type that isn't data (bad_type, path[0..*at]); 2 past MAX_DEPTH. */
static int encode(V v, Buf *b, int depth, int *at);

static int encode_err(Err *e, Buf *b, int depth, int *at) {
    put_u8(b, E_ERROR);
    put_str(b, e->kind);
    put_str(b, e->msg);
    put_opt(b, e->hint);
    put_opt(b, e->detail);
    put_u32(b, (uint32_t)e->site);
    put_u64(b, (uint64_t)e->ntrace);
    for (int i = 0; i < e->ntrace; i++) {
        put_opt(b, e->trace[i].name);
        put_u32(b, (uint32_t)e->trace[i].site);
    }
    step(depth, 0, NULL, ".data");
    int r = encode(e->data, b, depth + 1, at);
    if (r) return r;
    step(depth, 0, NULL, ".cause");
    return encode(e->cause, b, depth + 1, at);
}

static int encode(V v, Buf *b, int depth, int *at) {
    if (depth > MAX_DEPTH) return 2;
    switch (v.t) {
    case T_NULL: put_u8(b, E_NULL); return 0;
    case T_BOOL: put_u8(b, v.i ? E_TRUE : E_FALSE); return 0;
    case T_INT:
        put_u8(b, E_INT);
        put_u64(b, (uint64_t)v.i);
        return 0;
    case T_FLOAT: {
        uint64_t bits;
        memcpy(&bits, &v.f, 8);
        put_u8(b, E_FLOAT);
        put_u64(b, bits);
        return 0;
    }
    case T_STR:
        put_u8(b, E_STR);
        put_str(b, (Str *)v.o);
        return 0;
    case T_BYTES: {
        Bytes *x = (Bytes *)v.o;
        put_u8(b, E_BYTES);
        put_u64(b, x->len);
        v2_buf_add(b, (const char *)x->p, x->len);
        return 0;
    }
    case T_LIST: {
        List *l = (List *)v.o;
        put_u8(b, E_LIST);
        put_u64(b, l->len);
        for (size_t i = 0; i < l->len; i++) {
            step(depth, (int64_t)i, NULL, NULL);
            int r = encode(l->items[i], b, depth + 1, at);
            if (r) return r;
        }
        return 0;
    }
    case T_DICT: {
        Dict *d = (Dict *)v.o;
        put_u8(b, E_DICT);
        put_u64(b, d->n);
        for (size_t i = 0; i < d->used; i++) {
            if (!d->e[i].k) continue;
            put_str(b, d->e[i].k);
            step(depth, 0, d->e[i].k, NULL);
            int r = encode(d->e[i].v, b, depth + 1, at);
            if (r) return r;
        }
        return 0;
    }
    case T_ERROR: return encode_err((Err *)v.o, b, depth, at);
    default:
        bad_type = v2_type_name(v);
        *at = depth;
        return 1;
    }
}

static V decode(const uint8_t **p) {
    switch (get_u8(p)) {
    case E_NULL: return V2_NULLV;
    case E_FALSE: return v2_bool(0);
    case E_TRUE: return v2_bool(1);
    case E_INT: return v2_int((int64_t)get_u64(p));
    case E_FLOAT: return v2_float(v2_dbits(get_u64(p)));
    case E_STR: return v2_str(get_str(p));
    case E_BYTES: {
        size_t n = (size_t)get_u64(p);
        Bytes *b = v2_bytes_new(*p, n);
        *p += n;
        return v2_obj(T_BYTES, b);
    }
    case E_LIST: {
        size_t n = (size_t)get_u64(p);
        List *l = v2_list_new(n);
        for (size_t i = 0; i < n; i++) v2_list_add(l, decode(p));
        return v2_obj(T_LIST, l);
    }
    case E_DICT: {
        size_t n = (size_t)get_u64(p);
        Dict *d = v2_dict_new();
        for (size_t i = 0; i < n; i++) {
            Str *k = get_str(p);
            v2_dict_put(d, k, decode(p));
        }
        return v2_obj(T_DICT, d);
    }
    default: {
        Str *kind = get_str(p), *msg = get_str(p);
        Err *e = v2_error_new(kind, msg, V2_NULLV);
        e->hint = get_opt(p);
        e->detail = get_opt(p);
        e->site = (int)get_u32(p);
        e->ntrace = (int)get_u64(p);
        e->trace = v2_arr((size_t)e->ntrace * sizeof(TraceEnt));
        for (int i = 0; i < e->ntrace; i++) {
            e->trace[i].name = get_opt(p);
            e->trace[i].site = (int)get_u32(p);
        }
        e->data = decode(p);
        e->cause = decode(p);
        return v2_obj(T_ERROR, e);
    }
    }
}

/* -- the copies ------------------------------------------------------------------------------ */

/* The page the copies and the program share: [0] the next item, [1] stop, [2 + k] copy k's
 * item (UINT64_MAX: none). */
static uint64_t *board_new(int copies) {
    void *p = mmap(NULL, (size_t)(2 + copies) * 8, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) return NULL;
    uint64_t *b = p;
    for (int k = 0; k < copies; k++) b[2 + k] = UINT64_MAX;
    return b;
}

/* The write end of the pipe to the program this copy belongs to: a copy this one makes closes it. */
static int own_pipe = -1;
/* In a copy: its pipe, item, and the files its stdout and stderr go to. */
static int copy_pipe = -1, copy_out = -1, copy_err = -1, copy_same;
static uint64_t copy_item;

/* What fd's file holds (into an empty b), which is then emptied. */
static void take(int fd, Buf *b) {
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size == 0) return;
    size_t n = (size_t)st.st_size;
    b->p = v2_realloc(b->p, n + 1);
    b->cap = n + 1;
    while (b->len < n) {
        ssize_t r = pread(fd, b->p + b->len, n - b->len, (off_t)b->len);
        if (r <= 0) break;
        b->len += (size_t)r;
    }
    int r = ftruncate(fd, 0);
    (void)r;
    lseek(fd, 0, SEEK_SET);
}

/* The copy says what came of its item, with what the item printed. */
static void say(int kind, Buf *body) {
    v2_out_flush();
    Buf o = {0}, e = {0};
    take(copy_out, &o);
    if (!copy_same) take(copy_err, &e);
    Buf f = {0};
    put_u32(&f, (uint32_t)copy_item);
    put_u8(&f, kind);
    put_u64(&f, body->len);
    put_u64(&f, o.len);
    put_u64(&f, e.len);
    v2_buf_add(&f, body->p ? body->p : "", body->len);
    v2_buf_add(&f, o.p ? o.p : "", o.len);
    v2_buf_add(&f, e.p ? e.p : "", e.len);
    if (v2_write_all(copy_pipe, f.p, f.len)) _exit(1);
    free(f.p);
    free(o.p);
    free(e.p);
}

/* The live copies, for Ctrl+Z (io.c's `on_tstp`): they share the program's process group, so a
 * stop sent to the program alone doesn't reach them. Set and cleared on the program's thread, read
 * on the one that Ctrl+Z reaches; a reaped copy's entry is 0. */
volatile pid_t *v2_copy_pids;
volatile int v2_copy_count;

/* exit() in a copy: the program exits there, after what the items before printed. */
_Noreturn void v2_copy_exit(int code) {
    Buf body = {0};
    put_u32(&body, (uint32_t)code);
    say(EXITED, &body);
    _exit(0);
}

/* The error in v2_err, placed at site when it has no place, as bytes; one whose data or cause
 * can't come back comes without them. */
static int raised(int site, Buf *body) {
    v2_raise(site);
    int at = 0;
    if (encode_err(v2_err, body, 0, &at)) {
        body->len = 0;
        V data = v2_err->data, cause = v2_err->cause;
        v2_err->data = V2_NULLV;
        v2_err->cause = V2_NULLV;
        encode_err(v2_err, body, 0, &at);
        v2_err->data = data;
        v2_err->cause = cause;
    }
    return RAISED;
}

static void path_text(Buf *b, int n) {
    for (int d = 0; d < n; d++) {
        if (path[d].field) v2_buf_str(b, path[d].field);
        else if (path[d].k) {
            v2_buf_add(b, "[", 1);
            v2_quoted(b, path[d].k->p, path[d].k->len);
            v2_buf_add(b, "]", 1);
        } else {
            v2_buf_fmt(b, "[%lld]", (long long)path[d].i);
        }
    }
}

_Noreturn static void copy_main(List *items, V f, int site, int k, int pipe_w, uint64_t *board, int same, pid_t parent, const sigset_t *mask) {
    v2_out_in_copy();
    v2_in_copy = 1;
    pthread_sigmask(SIG_SETMASK, mask, NULL);
    v2_copy_count = 0;
    prctl(PR_SET_PDEATHSIG, SIGTERM);
    if (getppid() != parent) _exit(1);
    if (own_pipe >= 0) close(own_pipe);
    own_pipe = copy_pipe = pipe_w;
    int null = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (null >= 0) {
        dup2(null, 0);
        close(null);
    }
    const uint8_t *skipped;
    v2_stdin_take(SIZE_MAX, &skipped);
    int fds[2] = {-1, -1};
    for (int i = 0; i < (same ? 1 : 2); i++) {
        fds[i] = memfd_create(i ? "v2-err" : "v2-out", MFD_CLOEXEC);
        if (fds[i] < 0) {
            char name[] = "/tmp/v2-copy-XXXXXX";
            fds[i] = mkostemp(name, O_CLOEXEC);
            if (fds[i] >= 0) unlink(name);
        }
        if (fds[i] < 0) _exit(1);
    }
    if (same) fds[1] = fds[0];
    copy_out = fds[0];
    copy_err = fds[1];
    copy_same = same;
    dup2(copy_out, 1);
    dup2(copy_err, 2);
    for (;;) {
        if (__atomic_load_n(&board[1], __ATOMIC_SEQ_CST)) break;
        uint64_t i = __atomic_fetch_add(&board[0], 1, __ATOMIC_SEQ_CST);
        if (i >= items->len) break;
        __atomic_store_n(&board[2 + k], i, __ATOMIC_SEQ_CST);
        copy_item = i;
        V call[2] = {f, items->items[i]};
        v2_inc(call[0]);
        v2_inc(call[1]);
        V out = V2_NULLV;
        Buf body = {0};
        int kind = DONE, at = 0;
        if (v2_call(&call[0], 1, 0, NULL, site, &out)) kind = raised(site, &body);
        else {
            int r = encode(out, &body, 0, &at);
            if (r) {
                body.len = 0;
                Buf p = {0};
                path_text(&p, at);
                if (r == 1) v2_fail("TypeError", "parallel(): f(items[%llu]) returned a %s%s%.*s: only data comes back from a copy of the program (null, bool, int, float, str, bytes, list, dict, error)", (unsigned long long)i, bad_type, p.len ? " at " : "", (int)p.len, p.p ? p.p : "");
                else v2_fail("ValueError", "parallel(): f(items[%llu]) returned a value nested deeper than %d levels (a list or dict that holds itself?)", (unsigned long long)i, MAX_DEPTH);
                free(p.p);
                kind = raised(site, &body);
            }
            v2_rel(&out);
        }
        say(kind, &body);
        free(body.p);
        if (kind != DONE) break;
    }
    _exit(0);
}

typedef struct Copy {
    pid_t pid;
    int fd; /* -1 once its pipe closed */
    Buf buf;
    int status, reaped;
} Copy;

typedef struct Said {
    int kind, has;
    Buf body, out, err;
} Said;

static void reap(Copy *c) {
    while (!c->reaped) {
        int st = 0;
        pid_t r = waitpid(c->pid, &st, 0);
        if (r == c->pid || errno != EINTR) {
            c->status = st;
            c->reaped = 1;
            for (int k = 0; k < v2_copy_count; k++)
                if (v2_copy_pids[k] == c->pid) v2_copy_pids[k] = 0;
        }
    }
}

static void signal_open(Copy *cs, int n, int sig) {
    for (int k = 0; k < n; k++)
        if (cs[k].fd >= 0) kill(cs[k].pid, sig);
}

/* A copy that Ctrl+Z stopped only after the program went on (it stops by itself, `on_tstp`) goes on too. */
static void wake_copies(Copy *cs, int n) {
    for (int k = 0; k < n; k++) {
        siginfo_t info = {0};
        if (!cs[k].reaped && !waitid(P_PID, (id_t)cs[k].pid, &info, WSTOPPED | WNOWAIT | WNOHANG) && info.si_pid) kill(cs[k].pid, SIGCONT);
    }
}

/* Until deadline (v2_now's), wait for the copies' pipes to close, reaping each. */
static void wait_ends(Copy *cs, int n, double deadline) {
    struct pollfd *fds = v2_alloc(sizeof(struct pollfd) * (size_t)n);
    for (;;) {
        int m = 0;
        for (int k = 0; k < n; k++)
            if (cs[k].fd >= 0) fds[m++] = (struct pollfd){cs[k].fd, POLLIN, 0};
        double left = (deadline - v2_now()) * 1000;
        if (!m || left <= 0) break;
        if (poll(fds, (nfds_t)m, left < 1 ? 1 : left > 100 ? 100 : (int)left) <= 0) {
            wake_copies(cs, n);
            continue;
        }
        for (int j = 0; j < m; j++) {
            if (!fds[j].revents) continue;
            for (int k = 0; k < n; k++) {
                if (cs[k].fd != fds[j].fd) continue;
                char chunk[4096];
                ssize_t got = read(cs[k].fd, chunk, sizeof chunk);
                if (got == 0 || (got < 0 && errno != EINTR)) {
                    close(cs[k].fd);
                    cs[k].fd = -1;
                    reap(&cs[k]);
                }
            }
        }
    }
    free(fds);
}

/* Reap every copy: gentle (every item done), each ends on its own; else SIGTERM, then SIGKILL. */
static void stop_all(Copy *cs, int n, uint64_t *board, int gentle) {
    __atomic_store_n(&board[1], 1, __ATOMIC_SEQ_CST);
    if (!gentle) signal_open(cs, n, SIGTERM);
    wait_ends(cs, n, v2_now() + STOP_WAIT);
    if (gentle) {
        signal_open(cs, n, SIGTERM);
        wait_ends(cs, n, v2_now() + STOP_WAIT);
    }
    signal_open(cs, n, SIGKILL);
    for (int k = 0; k < n; k++) {
        if (cs[k].fd >= 0) close(cs[k].fd);
        cs[k].fd = -1;
        reap(&cs[k]);
    }
}

/* A signal's name, as `kill -l` spells it, as v2 names it (process.rs `signal_name`). */
static void signal_name(Buf *b, int sig) {
    static const struct {
        int sig;
        const char *name;
    } known[] = {
        {SIGHUP, "SIGHUP"}, {SIGINT, "SIGINT"}, {SIGQUIT, "SIGQUIT"}, {SIGILL, "SIGILL"}, {SIGTRAP, "SIGTRAP"},
        {SIGABRT, "SIGABRT"}, {SIGBUS, "SIGBUS"}, {SIGFPE, "SIGFPE"}, {SIGKILL, "SIGKILL"}, {SIGUSR1, "SIGUSR1"},
        {SIGSEGV, "SIGSEGV"}, {SIGUSR2, "SIGUSR2"}, {SIGPIPE, "SIGPIPE"}, {SIGALRM, "SIGALRM"}, {SIGTERM, "SIGTERM"},
        {SIGCHLD, "SIGCHLD"}, {SIGCONT, "SIGCONT"}, {SIGSTOP, "SIGSTOP"}, {SIGTSTP, "SIGTSTP"}, {SIGTTIN, "SIGTTIN"},
        {SIGTTOU, "SIGTTOU"}, {SIGURG, "SIGURG"}, {SIGXCPU, "SIGXCPU"}, {SIGXFSZ, "SIGXFSZ"}, {SIGVTALRM, "SIGVTALRM"},
        {SIGPROF, "SIGPROF"}, {SIGWINCH, "SIGWINCH"}, {SIGIO, "SIGIO"}, {SIGSYS, "SIGSYS"},
        {SIGSTKFLT, "SIGSTKFLT"}, {SIGPWR, "SIGPWR"},
    };
    for (size_t i = 0; i < sizeof known / sizeof known[0]; i++)
        if (known[i].sig == sig) {
            v2_buf_fmt(b, " (%s)", known[i].name);
            return;
        }
    if (sig == SIGRTMIN) v2_buf_str(b, " (SIGRTMIN)");
    else if (sig > SIGRTMIN && sig <= SIGRTMAX) v2_buf_fmt(b, " (SIGRTMIN+%d)", sig - SIGRTMIN);
}

static void ended_text(Buf *b, int st, int known) {
    v2_buf_str(b, "ended without its result");
    if (!known) return;
    if (WIFSIGNALED(st)) {
        v2_buf_fmt(b, " (killed by signal %d", WTERMSIG(st));
        signal_name(b, WTERMSIG(st));
        v2_buf_str(b, ")");
    } else if (WIFEXITED(st)) v2_buf_fmt(b, " (exit code %d)", WEXITSTATUS(st));
}

static void lost(Said *s, int st, int known) {
    s->has = 1;
    s->kind = LOST;
    ended_text(&s->body, st, known);
}

/* Up to 100 ms of what the copies say; a copy whose pipe closed without its item's word failed it. */
static void listen_copies(Copy *cs, int n, uint64_t *board, Said *said, size_t nitems, int64_t *first) {
    struct pollfd *fds = v2_alloc(sizeof(struct pollfd) * (size_t)n);
    int m = 0;
    for (int k = 0; k < n; k++)
        if (cs[k].fd >= 0) fds[m++] = (struct pollfd){cs[k].fd, POLLIN, 0};
    int r = poll(fds, (nfds_t)m, 100);
    if (r <= 0) wake_copies(cs, n);
    for (int j = 0; r > 0 && j < m; j++) {
        if (!fds[j].revents) continue;
        int k = 0;
        while (cs[k].fd != fds[j].fd) k++;
        Copy *c = &cs[k];
        char chunk[65536];
        ssize_t got = read(c->fd, chunk, sizeof chunk);
        if (got < 0 && errno == EINTR) continue;
        if (got > 0) {
            v2_buf_add(&c->buf, chunk, (size_t)got);
            while (c->buf.len >= HEAD) {
                uint64_t lens[3];
                memcpy(lens, c->buf.p + 5, 24);
                size_t total = HEAD + (size_t)(lens[0] + lens[1] + lens[2]);
                if (c->buf.len < total) break;
                uint32_t i;
                memcpy(&i, c->buf.p, 4);
                Said *s = &said[i];
                s->has = 1;
                s->kind = (unsigned char)c->buf.p[4];
                const char *p = c->buf.p + HEAD;
                v2_buf_add(&s->body, p, (size_t)lens[0]);
                v2_buf_add(&s->out, p + lens[0], (size_t)lens[1]);
                v2_buf_add(&s->err, p + lens[0] + lens[1], (size_t)lens[2]);
                if (s->kind != DONE && (*first < 0 || (int64_t)i < *first)) *first = i;
                memmove(c->buf.p, c->buf.p + total, c->buf.len - total);
                c->buf.len -= total;
            }
            continue;
        }
        close(c->fd);
        c->fd = -1;
        reap(c);
        uint64_t cur = __atomic_load_n(&board[2 + k], __ATOMIC_SEQ_CST);
        if (cur < nitems && !said[cur].has) {
            lost(&said[cur], c->status, 1);
            if (*first < 0 || (int64_t)cur < *first) *first = (int64_t)cur;
        }
    }
    free(fds);
}

static int64_t cores(void) {
    cpu_set_t set;
    if (sched_getaffinity(0, sizeof set, &set) == 0) return CPU_COUNT(&set);
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    return n > 0 ? n : 1;
}

int v2b_parallel(V *a, int site, V *out) {
    /* A program with blocks: the runtime it carries makes the copies, as the run does (23.6). */
    if (V2_CARRY) return v2_carried_builtin("parallel", a, 3, site, out);
    if (a[0].t != T_LIST) return v2_fail("TypeError", "parallel() argument 'items' must be a list, got %s", v2_type_name(a[0]));
    if (a[1].t != T_FUNC) return v2_fail("TypeError", "parallel() argument 'f' must be a func, got %s", v2_type_name(a[1]));
    int64_t workers = 0;
    if (a[2].t == T_INT) {
        if (a[2].i < 1) return v2_fail("ValueError", "parallel() argument 'workers' must be at least 1, got %lld", (long long)a[2].i);
        workers = a[2].i;
    } else if (a[2].t != T_NULL) return v2_fail("TypeError", "parallel() argument 'workers' must be an int or null, got %s", v2_type_name(a[2]));
    /* a snapshot of the list, as the copies see it */
    List *src = (List *)a[0].o, *items = v2_list_from(src->items, src->len);
    size_t n = items->len;
    if (!n) {
        v2_put(out, v2_obj(T_LIST, items));
        return 0;
    }
    int64_t want = workers ? workers : cores();
    int w = (int)((uint64_t)want < n ? want : (int64_t)n);
    int rc = 1;
    /* what was printed goes out now, as before a program starts (a reader gone stops the run;
     * another failure waits for the end), and each copy drops what is still held */
    v2_out_flush();
    uint64_t *board = board_new(w);
    if (!board) {
        v2_fail("Error", "parallel() cannot start its copies: %s", v2_strerror(errno));
        goto done_items;
    }
    int same = v2_same_stream();
    Copy *cs = v2_alloc(sizeof(Copy) * (size_t)w);
    memset(cs, 0, sizeof(Copy) * (size_t)w);
    int nc = 0, why = 0;
    pid_t parent = getpid();
    v2_out_fork_lock(1);
    /* The stop signals wait while this thread has the lock: `stop` waits half a second for it, so a
     * copy stopped before it let go of it (an item failed at once) took that long to end. */
    sigset_t mask;
    v2_stop_signals(SIG_BLOCK, &mask);
    for (int k = 0; k < w; k++) {
        int p[2];
        if (pipe2(p, O_CLOEXEC) != 0) {
            why = errno;
            break;
        }
        pid_t pid = fork();
        if (pid == 0) {
            v2_look_later();
            for (int j = 0; j < nc; j++) close(cs[j].fd);
            close(p[0]);
            copy_main(items, a[1], site, k, p[1], board, same, parent, &mask);
        }
        if (pid < 0) {
            why = errno;
            close(p[0]);
            close(p[1]);
            break;
        }
        close(p[1]);
        cs[nc++] = (Copy){pid, p[0], {0}, 0, 0};
    }
    v2_out_fork_lock(0);
    pthread_sigmask(SIG_SETMASK, &mask, NULL);
    /* (A smaller table isn't freed: Ctrl+Z may be reading it on another thread.) */
    static int room;
    if (nc > room) v2_copy_pids = v2_alloc(sizeof(pid_t) * (size_t)(room = nc));
    for (int k = 0; k < nc; k++) v2_copy_pids[k] = cs[k].pid;
    v2_copy_count = nc;
    if (!nc) {
        v2_fail("Error", "parallel() cannot start a copy of the program%s%s", why ? ": " : "", why ? v2_strerror(why) : "");
        goto done_board;
    }
    Said *said = v2_alloc(sizeof(Said) * n);
    memset(said, 0, sizeof(Said) * n);
    size_t shown = 0;
    int64_t first = -1;
    int failed_write = 0;
    for (;;) {
        while (shown < n && (first < 0 || (int64_t)shown <= first) && said[shown].has) {
            Said *s = &said[shown];
            if (s->out.len && v2_out(s->out.p, s->out.len)) {
                failed_write = 1;
                break;
            }
            if (s->err.len) {
                int e = v2_errout(s->err.p, s->err.len);
                if (e) {
                    v2_fail("IOError", "cannot write to stderr: %s", v2_strerror(e));
                    failed_write = 1;
                    break;
                }
            }
            shown++;
        }
        if (failed_write) break;
        if (first >= 0 ? (int64_t)shown > first : shown == n) break;
        int open = 0;
        for (int k = 0; k < nc; k++) open |= cs[k].fd >= 0;
        if (!open) {
            /* every copy ended, and this item has no word: a copy ended between taking it and saying so */
            int st = 0;
            for (int k = 0; k < nc && !st; k++) st = cs[k].status;
            lost(&said[shown], st, st != 0);
            first = (int64_t)shown;
            continue;
        }
        listen_copies(cs, nc, board, said, n, &first);
        if (first >= 0) {
            __atomic_store_n(&board[1], 1, __ATOMIC_SEQ_CST);
            for (int k = 0; k < nc; k++) {
                uint64_t cur = __atomic_load_n(&board[2 + k], __ATOMIC_SEQ_CST);
                if (cs[k].fd >= 0 && cur != UINT64_MAX && (int64_t)cur > first) kill(cs[k].pid, SIGTERM);
            }
        }
    }
    stop_all(cs, nc, board, !failed_write && first < 0);
    if (failed_write) rc = 1;
    else if (first < 0) {
        List *res = v2_list_new(n);
        for (size_t i = 0; i < n; i++) {
            const uint8_t *p = (const uint8_t *)said[i].body.p;
            v2_list_add(res, decode(&p));
        }
        v2_put(out, v2_obj(T_LIST, res));
        rc = 0;
    } else {
        Said *s = &said[first];
        const uint8_t *p = (const uint8_t *)s->body.p;
        if (s->kind == RAISED) {
            V e = decode(&p);
            v2_set_error((Err *)e.o);
        } else if (s->kind == EXITED) {
            /* the program ends here, as at an exit() in the loop */
            v2_exit((int)get_u32(&p));
        } else {
            Buf m = {0};
            v2_buf_fmt(&m, "parallel(): the copy of the program running items[%lld] ", (long long)first);
            v2_buf_add(&m, s->body.p ? s->body.p : "", s->body.len);
            v2_fail_str("Error", v2_buf_take(&m));
            v2_raise(site);
        }
    }
    for (size_t i = 0; i < n; i++) free(said[i].body.p), free(said[i].out.p), free(said[i].err.p);
    free(said);
done_board:
    v2_copy_count = 0;
    for (int k = 0; k < nc; k++) free(cs[k].buf.p);
    free(cs);
    munmap(board, (size_t)(2 + w) * 8);
done_items:
    v2_decref_obj(&items->h);
    return rc;
}
