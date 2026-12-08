/* Output, the run itself and the builtins (INTERNALS 5.10, 6.5). */
#include "v2rt.h"

#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

const Program *v2_prog;

/* -- output (5.10) ------------------------------------------------------------------------------ */

#define OUT_CAP 65536
static char out_buf[OUT_CAP];
static size_t out_len;
static int out_tty = -1;
static double last_flush;
static unsigned char last_byte, last_err_byte;
static int out_lost; /* an errno that lost output, reported at the end */

static double now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1e9;
}

/* Rust ignores SIGPIPE: a reader that went away ends the run with 141 (6.5). */
_Noreturn static void broken_pipe(void) { _exit(141); }

static int write_all(int fd, const char *p, size_t n) {
    while (n) {
        ssize_t w = write(fd, p, n);
        if (w < 0) {
            if (errno == EINTR) continue;
            return errno;
        }
        p += w;
        n -= (size_t)w;
    }
    return 0;
}

int v2_out_flush(void) {
    if (!out_len) return 0;
    int e = write_all(1, out_buf, out_len);
    last_byte = (unsigned char)out_buf[out_len - 1];
    out_len = 0;
    last_flush = now();
    if (e == EPIPE) broken_pipe();
    if (e && e != EBADF && !out_lost) out_lost = e;
    return 0;
}

void v2_out(const char *p, size_t n) {
    if (out_tty < 0) out_tty = isatty(1);
    while (n) {
        size_t room = OUT_CAP - out_len, k = n < room ? n : room;
        memcpy(out_buf + out_len, p, k);
        out_len += k;
        p += k;
        n -= k;
        if (out_len == OUT_CAP) v2_out_flush();
    }
    if (out_tty || now() - last_flush >= 0.1) v2_out_flush();
}

void v2_errout(const char *p, size_t n) {
    v2_out_flush();
    if (!n) return;
    int e = write_all(2, p, n);
    if (e == EPIPE) broken_pipe();
    last_byte = last_err_byte = (unsigned char)p[n - 1];
}

static int same_stream(void) {
    struct stat a, b;
    return fstat(1, &a) == 0 && fstat(2, &b) == 0 && a.st_dev == b.st_dev && a.st_ino == b.st_ino;
}

/* Before a report of V2's own: a line break when the program left its line unfinished (2.4). */
void v2_start_line(void) {
    v2_out_flush();
    int any = last_byte && last_byte != '\n', err = last_err_byte && last_err_byte != '\n';
    if ((any || err) && (same_stream() ? any : err)) v2_errout("\n", 1);
}

_Noreturn void v2_exit(int code) {
    v2_out_flush();
    if (out_lost) {
        v2_start_line();
        char msg[256];
        int n = snprintf(msg, sizeof msg, "v2: cannot write to stdout: %s\n", strerror(out_lost));
        v2_errout(msg, (size_t)n);
        if (code == 0) code = 1;
    }
    exit(code);
}

/* -- arguments, the run ------------------------------------------------------------------------- */

static int g_argc;
static char **g_argv;
static Str *exe_dir;

/* Text that may not be UTF-8, with U+FFFD for each bad sequence (lossy, as Rust decodes). */
static Str *lossy(const char *s, size_t n) {
    Buf b = {0};
    size_t i = 0;
    while (i < n) {
        unsigned char c = (unsigned char)s[i];
        size_t len = c < 0x80 ? 1 : (c & 0xE0) == 0xC0 ? 2 : (c & 0xF0) == 0xE0 ? 3 : (c & 0xF8) == 0xF0 ? 4 : 0;
        int ok = len && i + len <= n;
        for (size_t k = 1; ok && k < len; k++) ok = ((unsigned char)s[i + k] & 0xC0) == 0x80;
        if (ok && len == 2 && c < 0xC2) ok = 0;
        if (ok && len == 3) {
            unsigned char d = (unsigned char)s[i + 1];
            if ((c == 0xE0 && d < 0xA0) || (c == 0xED && d >= 0xA0)) ok = 0;
        }
        if (ok && len == 4) {
            unsigned char d = (unsigned char)s[i + 1];
            if ((c == 0xF0 && d < 0x90) || (c == 0xF4 && d >= 0x90) || c > 0xF4) ok = 0;
        }
        if (ok) {
            v2_buf_add(&b, s + i, len);
            i += len;
        } else {
            v2_buf_str(&b, "\xEF\xBF\xBD");
            /* Rust replaces each maximal invalid prefix: skip what can't start a sequence */
            i++;
            while (i < n && ((unsigned char)s[i] & 0xC0) == 0x80 && len > 1) {
                i++;
                len--;
            }
        }
    }
    return v2_buf_take(&b);
}

static int run_entry(void) {
    int r = v2_prog->entry();
    if (r) {
        v2_start_line();
        v2_report(v2_err);
        return 1;
    }
    return 0;
}

/* The program's thread: its stack's top and how much of it calls may use (5.9's guard). */
char *v2_stack_base;
size_t v2_stack_limit, v2_stack_size;

static void *thread_main(void *code) {
    /* the frame's own address: a local's may be elsewhere (ASan's fake stacks) */
    v2_stack_base = __builtin_frame_address(0);
    *(int *)code = run_entry();
    return NULL;
}

/* Ctrl+C and the other stops (6.5): what was printed and held goes out, nothing else is
 * printed, and the program ends by the signal, which a shell shows as 128 + its number. */
static void stop(int sig) {
    size_t n = out_len, done = 0;
    while (done < n) {
        ssize_t w = write(1, out_buf + done, n - done);
        if (w <= 0) break;
        done += (size_t)w;
    }
    signal(sig, SIG_DFL);
    raise(sig);
}

int v2_main(int argc, char **argv, const Program *p) {
    v2_prog = p;
    g_argc = argc;
    g_argv = argv;
    signal(SIGPIPE, SIG_IGN);
    signal(SIGINT, stop);
    signal(SIGTERM, stop);
    signal(SIGHUP, stop);
    signal(SIGQUIT, stop);
    /* the builtins' frame: one function value per builtin */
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
    /* The program runs on a thread with a big stack, as V2's interpreter thread does (1.3). */
    int code = 0;
    pthread_attr_t attr;
    pthread_t t;
    pthread_attr_init(&attr);
    size_t sizes[] = {(size_t)256 << 20, (size_t)64 << 20, (size_t)16 << 20};
    int started = 0;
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
        /* the main thread's own stack, whatever its size: a guard for 8 MiB */
        v2_stack_size = (size_t)8 << 20;
        v2_stack_limit = v2_stack_size / 8 * 7;
        thread_main(&code);
    }
    v2_exit(code);
}

/* -- argument helpers --------------------------------------------------------------------------- */

static int str_arg(V v, const char *f, const char *param, Str **out) {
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
        else if (v.t == T_INT) v2_buf_fmt(&b, "%lld", (long long)v.i);
        else if (v2_repr(&b, v, 0, site)) {
            free(b.p);
            return 1;
        }
    }
    v2_buf_add(&b, end->p, end->len);
    if (on_stderr) v2_errout(b.p, b.len);
    else v2_out(b.p, b.len);
    free(b.p);
    *out = V2_NULLV;
    return 0;
}

int v2b_error(V *a, int site, V *out) {
    (void)site;
    Str *kind, *msg;
    if (str_arg(a[0], "error", "type", &kind)) return 1;
    if (!kind->len) return v2_fail("ValueError", "error() argument 'type' must not be empty");
    if (a[1].t == T_NULL)
        return v2_fail("ArityError", "error() needs a type and a message, as in error(\"ValueError\", \"%s\"); throw \"%s\" throws a plain Error", kind->p, kind->p);
    if (str_arg(a[1], "error", "message", &msg)) return 1;
    kind->h.rc++;
    msg->h.rc++;
    v2_inc(a[2]);
    *out = v2_obj(T_ERROR, v2_error_new(kind, msg, a[2]));
    return 0;
}

int v2b_len(V *a, int site, V *out) {
    (void)site;
    V x = a[0];
    switch (x.t) {
    case T_STR: *out = v2_int(v2_str_chars((Str *)x.o)); return 0;
    case T_BYTES: *out = v2_int((int64_t)((Bytes *)x.o)->len); return 0;
    case T_LIST: *out = v2_int((int64_t)((List *)x.o)->len); return 0;
    case T_DICT: *out = v2_int((int64_t)((Dict *)x.o)->n); return 0;
    }
    return v2_fail("TypeError", "len() needs a str, bytes, list or dict, got %s", v2_type_name(x));
}

int v2b_type(V *a, int site, V *out) {
    (void)site;
    *out = v2_str(v2_str_cstr(v2_type_name(a[0])));
    return 0;
}

int v2b_str(V *a, int site, V *out) {
    v2_inc(a[0]);
    V x = a[0];
    return v2_str_of(&x, site, out);
}

int v2b_bool(V *a, int site, V *out) {
    (void)site;
    *out = v2_bool(v2_truthy(a[0]));
    return 0;
}

/* A ValueError whose message holds the text as it is, NULs too. */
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
        break;
    }
    for (;;) {
        if (b > a && is_ws((unsigned char)p[b - 1])) { b--; continue; }
        if (b >= a + 2 && (unsigned char)p[b - 2] == 0xC2 && ((unsigned char)p[b - 1] == 0x85 || (unsigned char)p[b - 1] == 0xA0)) { b -= 2; continue; }
        if (b >= a + 3 && (unsigned char)p[b - 3] == 0xE2 && (unsigned char)p[b - 2] == 0x80 &&
            (((unsigned char)p[b - 1] >= 0x80 && (unsigned char)p[b - 1] <= 0x8A) || (unsigned char)p[b - 1] == 0xA8 || (unsigned char)p[b - 1] == 0xA9 || (unsigned char)p[b - 1] == 0xAF)) { b -= 3; continue; }
        if (b >= a + 3 && (unsigned char)p[b - 3] == 0xE3 && (unsigned char)p[b - 2] == 0x80 && (unsigned char)p[b - 1] == 0x80) { b -= 3; continue; }
        break;
    }
    *tp = p + a;
    *tn = b - a;
}

int v2b_int(V *a, int site, V *out) {
    (void)site;
    V x = a[0];
    switch (x.t) {
    case T_INT: *out = x; return 0;
    case T_BOOL: *out = v2_int(x.i); return 0;
    case T_FLOAT: {
        double t = trunc(x.f);
        if (!isfinite(x.f) || !(t >= -9223372036854775808.0 && t < 9223372036854775808.0)) {
            Buf b = {0};
            v2_float_text(&b, x.f);
            v2_fail("ValueError", "cannot convert %s to int", b.p);
            free(b.p);
            return 1;
        }
        *out = v2_int((int64_t)t);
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
        if (!ok) return quoted_fail("invalid int: '", s, "'");
        int neg = t[0] == '-';
        uint64_t m = 0, limit = neg ? (uint64_t)INT64_MAX + 1 : (uint64_t)INT64_MAX;
        for (size_t k = i; k < n; k++) {
            uint64_t d = (uint64_t)(t[k] - '0');
            if (m > (limit - d) / 10) return quoted_fail("int out of range: '", s, "'");
            m = m * 10 + d;
        }
        *out = v2_int(neg ? (int64_t)(0 - m) : (int64_t)m);
        return 0;
    }
    case T_NULL: return null_number("int");
    }
    return v2_fail("TypeError", "int() can't convert %s", v2_type_name(x));
}

/* Rust's f64::from_str: decimal, an exponent, inf, infinity and nan in any case, a sign. */
static int parse_float(const char *t, size_t n, double *x) {
    char buf[512];
    if (n == 0 || n >= sizeof buf) {
        if (n == 0) return 0;
    }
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
    case T_FLOAT: *out = x; return 0;
    case T_INT: *out = v2_float((double)x.i); return 0;
    case T_BOOL: *out = v2_float((double)x.i); return 0;
    case T_STR: {
        Str *s = (Str *)x.o;
        const char *t;
        size_t n;
        double d;
        trim(s->p, s->len, &t, &n);
        if (!parse_float(t, n, &d)) return quoted_fail("invalid float: '", s, "'");
        *out = v2_float(d);
        return 0;
    }
    case T_NULL: return null_number("float");
    }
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
    *out = v2_obj(T_LIST, l);
    return 0;
}

int v2b_args(V *a, int site, V *out) {
    (void)a;
    (void)site;
    List *l = v2_list_new(g_argc > 1 ? (size_t)(g_argc - 1) : 0);
    for (int i = 1; i < g_argc; i++) v2_list_push(l, v2_str(lossy(g_argv[i], strlen(g_argv[i]))));
    *out = v2_obj(T_LIST, l);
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
        *out = V2_NULLV;
        return 0;
    }
    msg->h.rc++;
    return v2_fail_str("AssertionError", msg);
}

int v2b_getenv(V *a, int site, V *out) {
    (void)site;
    Str *name;
    if (str_arg(a[0], "getenv", "name", &name)) return 1;
    if (memchr(name->p, 0, name->len)) {
        Buf q = {0};
        v2_quoted(&q, name->p, name->len);
        int r = v2_fail("ValueError", "invalid environment variable name: %s: a name can't contain a NUL character", q.p);
        free(q.p);
        return r;
    }
    if (!name->len || memchr(name->p, '=', name->len)) return v2_fail("ValueError", "invalid environment variable name: '%s'", name->p);
    const char *v = getenv(name->p);
    if (v) *out = v2_str(lossy(v, strlen(v)));
    else {
        *out = a[1];
        v2_inc(*out);
    }
    return 0;
}

int v2b_time(V *a, int site, V *out) {
    (void)a;
    (void)site;
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    *out = v2_float((double)ts.tv_sec + (double)ts.tv_nsec / 1e9);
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
    *out = V2_NULLV;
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
    *out = best;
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
    *out = total;
    return 0;
}

int v2b_abs(V *a, int site, V *out) {
    (void)site;
    if (a[0].t == T_INT) {
        if (a[0].i == INT64_MIN) return v2_fail("ValueError", "integer overflow in abs()");
        *out = v2_int(a[0].i < 0 ? -a[0].i : a[0].i);
        return 0;
    }
    if (a[0].t == T_FLOAT) {
        *out = v2_float(fabs(a[0].f));
        return 0;
    }
    return v2_fail("TypeError", "abs() needs an int or float, got %s", v2_type_name(a[0]));
}

int v2b_round(V *a, int site, V *out) {
    (void)site;
    int64_t digits;
    if (int_arg(a[1], "round", "digits", &digits)) return 1;
    if (digits < 0) return v2_fail("ValueError", "round() argument 'digits' must be >= 0, got %lld", (long long)digits);
    if (a[0].t == T_INT) {
        *out = a[0];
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
                *out = v2_int(n);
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
        *out = a[0];
        return 0;
    }
    char buf[1024];
    snprintf(buf, sizeof buf, "%.*f", (int)digits, x);
    *out = v2_float(strtod(buf, NULL));
    return 0;
}

int v2b_div(V *a, int site, V *out) {
    (void)site;
    int64_t x, y;
    if (int_arg(a[0], "div", "a", &x) || int_arg(a[1], "div", "b", &y)) return 1;
    if (y == 0) return v2_fail("ValueError", "division by zero");
    if (x == INT64_MIN && y == -1) return v2_fail("ValueError", "integer overflow in div()");
    int64_t q = x / y;
    *out = v2_int(x % y != 0 && ((x < 0) != (y < 0)) ? q - 1 : q);
    return 0;
}

int v2b_to_v2(V *a, int site, V *out) {
    (void)site;
    *out = a[0];
    v2_inc(*out);
    return 0;
}

int v2b_script_dir(V *a, int site, V *out) {
    (void)a;
    (void)site;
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
        exe_dir = lossy(path, strlen(path));
        exe_dir->h.rc = V2_IMMORTAL;
    }
    exe_dir->h.rc++;
    *out = v2_str(exe_dir);
    return 0;
}
