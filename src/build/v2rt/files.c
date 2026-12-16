/* The file builtins (DOCS 5.10): read_file, write_file, exists, list_dir, make_dir and
 * remove_file, with the messages and hints `v2 app.v2` gives on Linux (src/runtime/builtins.rs
 * `file_error_hint`, `shell_shorthand`, `slash_after_a_file`; src/runtime/module.rs
 * `link_error`, `unicode_twin`). Paths are read as Rust's `Path` reads a Unix path. */
#include "v2rt.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pwd.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

uint32_t v2_utf8_next(const char *s, size_t n, size_t *i);
uint32_t *v2_nfc(const char *s, size_t len, size_t *n);
int v2_alnum(uint32_t c);
size_t v2_stdin_take(Buf *b);
size_t v2_utf8_valid(const uint8_t *p, size_t n, int *cut);
const char *v2_not_utf8_kind(const uint8_t *b, size_t n, int start);
int v2_cut_utf8(const uint8_t *good, size_t n, int cut);
const char *v2_code_page_way(void);
extern int g_argc;
extern char **g_argv;
extern char **environ;

/* Errors that aren't the OS's: Rust's own for a path holding NUL (InvalidInput), and
 * create_dir_all's for a root it can't make. */
#define NUL_ERR (-1000)
#define TREE_ERR (-1001)

static const char *os_msg(int e) {
    if (e == NUL_ERR) return "file name contained an unexpected NUL byte";
    if (e == TREE_ERR) return "failed to create whole tree";
    return v2_strerror(e);
}

/* The 1 GiB the most a read takes (5.10); debug builds of v2 take V2_TEST_MAX_READ. */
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

/* -- text of messages --------------------------------------------------------------------------- */

static int is_stand_in(uint32_t c) {
    return (c >= 0xF001 && c <= 0xF01F) || c == 0xF022 || c == 0xF02A || c == 0xF03A || c == 0xF03C || c == 0xF03E ||
           c == 0xF03F || c == 0xF05C || c == 0xF07C;
}

/* `lines`: a line break and a tab stay as they are (v2_shown_text). */
static void shown_chars(Buf *b, const char *p, size_t n, int lines) {
    size_t i = 0;
    while (i < n) {
        size_t at = i;
        uint32_t c = v2_utf8_next(p, n, &i);
        if (lines && (c == '\n' || c == '\t')) v2_buf_add(b, p + at, i - at);
        else if (c == '\n') v2_buf_str(b, "\\n");
        else if (c == '\r') v2_buf_str(b, "\\r");
        else if (c == '\t') v2_buf_str(b, "\\t");
        else if (c < 0x20 || (c >= 0x7F && c <= 0x9F) || (c >= 0x202A && c <= 0x202E) || (c >= 0x2066 && c <= 0x2069) ||
                 is_stand_in(c))
            v2_buf_fmt(b, "\\u{%x}", c);
        else v2_buf_add(b, p + at, i - at);
    }
}

void v2_shown_path(Buf *b, const char *p, size_t n) { shown_chars(b, p, n, 0); }

void v2_shown_text(Buf *b, const char *p, size_t n) { shown_chars(b, p, n, 1); }

static void shown(Buf *b, const char *p, size_t n) { v2_shown_path(b, p, n); }

static int has_control(const char *p, size_t n) {
    for (size_t i = 0; i < n; i++) {
        unsigned char c = (unsigned char)p[i];
        if (c < 0x20 || c == 0x7F) return 1;
        if (c == 0xC2 && i + 1 < n && (unsigned char)p[i + 1] >= 0x80 && (unsigned char)p[i + 1] <= 0x9F) return 1;
    }
    return 0;
}

/* An IOError of msg, with hint (either may be taken as is). */
static int io_fail(Buf *msg, Buf *hint) {
    v2_fail_str("IOError", v2_buf_take(msg));
    if (hint && hint->p) v2_err->hint = v2_buf_take(hint);
    else if (hint) free(hint->p);
    return 1;
}

/* `cannot VERB 'PATH': ` */
static void cannot(Buf *b, const char *verb, const char *p, size_t n) {
    v2_buf_fmt(b, "cannot %s '", verb);
    shown(b, p, n);
    v2_buf_str(b, "': ");
}

static const char *builtin_name(const char *verb) {
    if (!strcmp(verb, "read")) return "read_file";
    if (!strcmp(verb, "write")) return "write_file";
    if (!strcmp(verb, "check")) return "exists";
    if (!strcmp(verb, "list")) return "list_dir";
    if (!strcmp(verb, "create")) return "make_dir";
    return "remove_file";
}

/* cli::shell_word on Unix: as is, in '…' when the shell would read something in it, else "…". */
static void shell_word(Buf *b, const char *s, size_t n) {
    int special = 0, plain = n > 0;
    for (size_t i = 0; i < n; i++)
        if (strchr("$`\"\\!", s[i]) && s[i]) special = 1;
    if (special) {
        v2_buf_add(b, "'", 1);
        for (size_t i = 0; i < n; i++) {
            if (s[i] == '\'') v2_buf_str(b, "'\\''");
            else v2_buf_add(b, s + i, 1);
        }
        v2_buf_add(b, "'", 1);
        return;
    }
    for (size_t i = 0; i < n && plain;) {
        uint32_t c = v2_utf8_next(s, n, &i);
        plain = v2_alnum(c) || (c < 0x80 && c && strchr("._-+~\\/:", (int)c));
    }
    if (plain) v2_buf_add(b, s, n);
    else {
        v2_buf_add(b, "\"", 1);
        v2_buf_add(b, s, n);
        v2_buf_add(b, "\"", 1);
    }
}

/* -- the OS, as Rust's std::fs calls it --------------------------------------------------------- */

/* A NUL-terminated copy of p, or NUL_ERR when p holds a NUL (Rust refuses such a path). */
/* p as the OS is given it: a NUL-terminated copy. Cosmopolitan (--ape) reads `/zip` and
 * `/zip/…` as the program's own embedded zip, so there they are written `/./zip…`, the file
 * system's. */
char *v2_os_path(const char *p, size_t n) {
#ifdef __COSMOPOLITAN__
    int zip = n >= 4 && !memcmp(p, "/zip", 4) && (n == 4 || p[4] == '/');
#else
    int zip = 0;
#endif
    char *z = v2_alloc(n + 3);
    if (zip) memcpy(z, "/.", 2);
    memcpy(z + (zip ? 2 : 0), p, n);
    z[n + (zip ? 2 : 0)] = 0;
    return z;
}

static int zpath(const char *p, size_t n, char **z) {
    if (memchr(p, 0, n)) return NUL_ERR;
    *z = v2_os_path(p, n);
    return 0;
}

static int p_stat(const char *p, size_t n, struct stat *st, int follow) {
    char *z;
    int e = zpath(p, n, &z);
    if (e) return e;
    int r = follow ? stat(z, st) : lstat(z, st);
    e = r ? errno : 0;
    free(z);
    return e;
}

static int exists_(const char *p, size_t n) {
    struct stat st;
    return p_stat(p, n, &st, 1) == 0;
}

static int is_dir_(const char *p, size_t n) {
    struct stat st;
    return p_stat(p, n, &st, 1) == 0 && S_ISDIR(st.st_mode);
}

static int is_file_(const char *p, size_t n) {
    struct stat st;
    return p_stat(p, n, &st, 1) == 0 && S_ISREG(st.st_mode);
}

/* -- paths as Rust's Path reads them ------------------------------------------------------------ */

/* The root or a leading `.`, before the names. */
static size_t before_body(const char *s, size_t n) {
    if (n && s[0] == '/') return 1;
    if (n && s[0] == '.' && (n == 1 || s[1] == '/')) return 1;
    return 0;
}

/* The last name (or `..`) of s, separators and `.` parts after it skipped: s[*k, *e). */
static int last_comp(const char *s, size_t n, size_t *k, size_t *e) {
    size_t b = before_body(s, n), end = n;
    for (;;) {
        while (end > b && s[end - 1] == '/') end--;
        if (end <= b) return 0;
        size_t st = end;
        while (st > b && s[st - 1] != '/') st--;
        if (end - st == 1 && s[st] == '.') {
            end = st;
            continue;
        }
        *k = st;
        *e = end;
        return 1;
    }
}

/* Path::parent: the length of the prefix of s that is its parent; 0 when there is none. */
static int parent(const char *s, size_t n, size_t *pn) {
    size_t k, e;
    if (!last_comp(s, n, &k, &e)) {
        if (n && s[0] == '.' && before_body(s, n)) {
            *pn = 0;
            return 1;
        }
        return 0;
    }
    size_t b = before_body(s, n), end = k;
    for (;;) {
        while (end > b && s[end - 1] == '/') end--;
        if (end <= b) break;
        size_t st = end;
        while (st > b && s[st - 1] != '/') st--;
        if (end - st == 1 && s[st] == '.') {
            end = st;
            continue;
        }
        break;
    }
    *pn = end;
    return 1;
}

/* Path::file_name: the last part when it is a name. */
static int file_name(const char *s, size_t n, size_t *k, size_t *e) {
    if (!last_comp(s, n, k, e)) return 0;
    return !(*e - *k == 2 && s[*k] == '.' && s[*k + 1] == '.');
}

/* module::trim_separators: without the separators at the end and the `.` parts after them. */
static size_t trim_seps(const char *s, size_t n) {
    while (n && s[n - 1] == '/') n--;
    while (n >= 2 && s[n - 1] == '.' && s[n - 2] == '/') {
        n--;
        while (n && s[n - 1] == '/') n--;
    }
    return n;
}

/* Path::components, front to back: 'R' the root, 'C' a leading `.`, 'P' `..`, 'N' a name. */
typedef struct It {
    const char *s;
    size_t n, i;
    int started;
} It;

static int next_comp(It *it, size_t *k, size_t *e, char *kind) {
    if (!it->started) {
        it->started = 1;
        if (before_body(it->s, it->n)) {
            *k = 0;
            *e = 1;
            *kind = it->s[0] == '/' ? 'R' : 'C';
            it->i = 1;
            return 1;
        }
    }
    for (;;) {
        while (it->i < it->n && it->s[it->i] == '/') it->i++;
        if (it->i >= it->n) return 0;
        size_t st = it->i;
        while (it->i < it->n && it->s[it->i] != '/') it->i++;
        if (it->i - st == 1 && it->s[st] == '.') continue;
        *k = st;
        *e = it->i;
        *kind = it->i - st == 2 && it->s[st] == '.' && it->s[st + 1] == '.' ? 'P' : 'N';
        return 1;
    }
}

static size_t ncomps(const char *s, size_t n) {
    It it = {s, n, 0, 0};
    size_t k, e, c = 0;
    char kind;
    while (next_comp(&it, &k, &e, &kind)) c++;
    return c;
}

/* PathBuf::push of one part. */
static void push(Buf *b, const char *p, size_t n) {
    if (n && p[0] == '/') b->len = 0;
    else if (b->len && b->p[b->len - 1] != '/') v2_buf_add(b, "/", 1);
    v2_buf_add(b, p, n);
}

/* PathBuf::pop. */
static void pop(Buf *b) {
    size_t pn;
    if (b->len && parent(b->p, b->len, &pn)) {
        b->len = pn;
        b->p[pn] = 0;
    }
}

/* module::link_target: where the link `at` points, a relative target from the link's folder,
 * made absolute and its `.` and `..` parts taken out (span::absolute_clean). */
static void link_target(const char *at, size_t an, const char *to, size_t tn, Buf *out) {
    if (tn && to[0] == '/') {
        v2_buf_add(out, to, tn);
        return;
    }
    size_t pn;
    const char *folder = ".";
    size_t fn = 1;
    if (parent(at, an, &pn) && pn) {
        folder = at;
        fn = pn;
    }
    Buf j = {0};
    char *z, *real = NULL;
    if (!zpath(folder, fn, &z)) {
        real = realpath(z, NULL);
        free(z);
    }
    if (real) v2_buf_str(&j, real);
    else v2_buf_add(&j, folder, fn);
    free(real);
    push(&j, to, tn);
    Buf abs = {0};
    if (j.len && j.p[0] == '/') v2_buf_add(&abs, j.p, j.len);
    else {
        char *cwd = getcwd(NULL, 0);
        if (cwd) {
            v2_buf_str(&abs, cwd);
            push(&abs, j.p, j.len);
            free(cwd);
        } else
            v2_buf_add(&abs, j.p, j.len);
    }
    free(j.p);
    Buf clean = {0};
    v2_buf_add(&clean, "", 0);
    It it = {abs.p, abs.len, 0, 0};
    size_t k, e;
    char kind;
    while (next_comp(&it, &k, &e, &kind)) {
        if (kind == 'C') continue;
        if (kind == 'P') pop(&clean);
        else push(&clean, abs.p + k, e - k);
    }
    free(abs.p);
    v2_buf_add(out, clean.p, clean.len);
    free(clean.p);
}

static int read_link(const char *p, size_t n, Buf *out) {
    char *z;
    if (zpath(p, n, &z)) return 0;
    size_t cap = 256;
    for (;;) {
        char *buf = v2_alloc(cap);
        ssize_t r = readlink(z, buf, cap);
        if (r < 0) {
            free(buf);
            free(z);
            return 0;
        }
        if ((size_t)r < cap) {
            v2_buf_add(out, buf, (size_t)r);
            free(buf);
            free(z);
            return 1;
        }
        free(buf);
        cap *= 2;
    }
}

/* -- links that lead nowhere (module::link_problem, link_error; DOCS 3.10) ---------------------- */

typedef struct Link {
    int found, looped, has_target;
    size_t comps; /* the link is the path's first `comps` parts */
    Buf target;
} Link;

static void link_problem(const char *s, size_t n, Link *L) {
    memset(L, 0, sizeof *L);
    It it = {s, n, 0, 0};
    size_t k, e;
    char kind;
    Buf at = {0};
    v2_buf_add(&at, "", 0);
    while (next_comp(&it, &k, &e, &kind)) {
        L->comps++;
        push(&at, s + k, e - k);
        if (kind != 'N') continue;
        struct stat st;
        if (p_stat(at.p, at.len, &st, 0)) break;
        if (!S_ISLNK(st.st_mode)) continue;
        int r = p_stat(at.p, at.len, &st, 1);
        if (!r) continue;
        if (r == ENOENT) {
            Buf to = {0};
            if (read_link(at.p, at.len, &to)) {
                L->has_target = 1;
                link_target(at.p, at.len, to.p ? to.p : "", to.len, &L->target);
            }
            free(to.p);
            L->found = 1;
        } else if (r == ELOOP) {
            L->found = L->looped = 1;
        }
        break;
    }
    free(at.p);
}

/* A path through such a link: what is wrong and what fixes it, nothing else (5.10). */
static int link_error(const char *verb, const char *s, size_t n) {
    Link L;
    link_problem(s, n, &L);
    if (!L.found) return 0;
    /* The link as written: the first beginning of the path that has its parts. */
    size_t wn = n;
    for (size_t i = 0; i <= n; i++) {
        if (i < n && s[i] != '/') continue;
        if (ncomps(s, i) == L.comps) {
            wn = i;
            break;
        }
    }
    int whole = L.comps == ncomps(s, n);
    Buf name = {0};
    if (whole) v2_buf_str(&name, "it");
    else {
        v2_buf_add(&name, "'", 1);
        v2_buf_add(&name, s, wn);
        v2_buf_add(&name, "'", 1);
    }
    Buf raw = {0};
    v2_buf_fmt(&raw, "cannot %s '", verb);
    v2_buf_add(&raw, s, n);
    v2_buf_str(&raw, "': ");
    v2_buf_add(&raw, name.p, name.len);
    if (L.looped) v2_buf_str(&raw, " is a link in a loop");
    else if (L.has_target) {
        v2_buf_str(&raw, " is a link to ");
        v2_buf_add(&raw, L.target.p, L.target.len);
        v2_buf_str(&raw, ", which isn't there");
    } else
        v2_buf_str(&raw, " is a link to something that isn't there");
    Buf fix = {0};
    v2_buf_str(&fix, "remove the link (rm ");
    shell_word(&fix, s, wn);
    if (L.has_target && !L.looped) {
        v2_buf_str(&fix, "), or make ");
        v2_buf_add(&fix, L.target.p, L.target.len);
    } else
        v2_buf_str(&fix, "), or point it somewhere else");
    Buf msg = {0}, hint = {0};
    shown(&msg, raw.p, raw.len);
    shown(&hint, fix.p, fix.len);
    free(raw.p);
    free(fix.p);
    free(name.p);
    free(L.target.p);
    return io_fail(&msg, &hint);
}

/* -- names in another Unicode form (module::unicode_twin, folder_twin) -------------------------- */

static int is_ascii(const char *s, size_t n) {
    for (size_t i = 0; i < n; i++)
        if ((unsigned char)s[i] >= 0x80) return 0;
    return 1;
}

static int same_cps(const uint32_t *a, size_t an, const uint32_t *b, size_t bn) {
    return an == bn && (!an || !memcmp(a, b, an * sizeof *a));
}

static int unicode_twin(const char *folder, size_t fn, const char *name, size_t nn, Buf *out) {
    char *z;
    if (zpath(folder, fn, &z)) return 0;
    DIR *d = opendir(z);
    free(z);
    if (!d) return 0;
    size_t wn;
    uint32_t *want = v2_nfc(name, nn, &wn);
    int found = 0;
    struct dirent *ent;
    while (!found && (ent = readdir(d))) {
        const char *t = ent->d_name;
        size_t tn = strlen(t);
        if (!strcmp(t, ".") || !strcmp(t, "..")) continue;
        int cut;
        if (v2_utf8_valid((const uint8_t *)t, tn, &cut) != tn) continue;
        if ((tn == nn && !memcmp(t, name, nn)) || (is_ascii(t, tn) && is_ascii(name, nn))) continue;
        size_t cn;
        uint32_t *c = v2_nfc(t, tn, &cn);
        if (same_cps(c, cn, want, wn)) {
            found = 1;
            /* Is the twin itself composed? */
            size_t on = 0, i = 0;
            uint32_t *own = v2_alloc((tn + 1) * sizeof *own);
            while (i < tn) own[on++] = v2_utf8_next(t, tn, &i);
            int composed = same_cps(c, cn, own, on);
            free(own);
            const char *how = "decomposed Unicode (letters plus combining accents, as macOS writes names)";
            v2_buf_str(out, "there is a '");
            v2_buf_add(out, t, tn);
            if (!composed) v2_buf_fmt(out, "' whose name looks the same but is written in %s: rename it", how);
            else v2_buf_fmt(out, "' whose name looks the same, but the name given is written in %s: type it again", how);
        }
        free(c);
    }
    free(want);
    closedir(d);
    return found;
}

static int folder_twin(const char *s, size_t n, Buf *out) {
    size_t m;
    if (!parent(s, n, &m) || !m || is_dir_(s, m)) return 0;
    size_t up;
    while (parent(s, m, &up) && up && !is_dir_(s, up)) m = up;
    size_t k, e;
    if (!file_name(s, m, &k, &e)) return 0;
    if (parent(s, m, &up) && up) return unicode_twin(s, up, s + k, e - k, out);
    return unicode_twin(".", 1, s + k, e - k, out);
}

/* -- shell shorthand (5.10) --------------------------------------------------------------------- */

/* config::unexpanded: the first shell variable in s (`%X%`, `$env:X`, `${X}`, `$X` with no
 * lowercase letter), as [*at, *at + *len). */
static int unexpanded(const char *b, size_t n, size_t *at, size_t *len) {
#define STARTS(i) ((i) < n && (((b[i] | 32) >= 'a' && (b[i] | 32) <= 'z') || b[i] == '_'))
    for (size_t i = 0; i < n; i++) {
        if (b[i] == '%' && STARTS(i + 1)) {
            size_t e = i + 1;
            while (e < n && (((b[e] | 32) >= 'a' && (b[e] | 32) <= 'z') || (b[e] >= '0' && b[e] <= '9') || b[e] == '_' || b[e] == '(' || b[e] == ')')) e++;
            if (e < n && b[e] == '%') {
                *at = i;
                *len = e + 1 - i;
                return 1;
            }
        } else if (b[i] == '$') {
            if (n - i - 1 >= 4 && !memcmp(b + i + 1, "env:", 4) && STARTS(i + 5)) {
                size_t e = i + 5;
                while (e < n && (((b[e] | 32) >= 'a' && (b[e] | 32) <= 'z') || (b[e] >= '0' && b[e] <= '9') || b[e] == '_')) e++;
                *at = i;
                *len = e - i;
                return 1;
            }
            if (i + 1 < n && b[i + 1] == '{' && STARTS(i + 2)) {
                size_t e = i + 2;
                while (e < n && (((b[e] | 32) >= 'a' && (b[e] | 32) <= 'z') || (b[e] >= '0' && b[e] <= '9') || b[e] == '_')) e++;
                if (e < n && b[e] == '}') {
                    *at = i;
                    *len = e + 1 - i;
                    return 1;
                }
            } else if (STARTS(i + 1)) {
                size_t e = i + 1;
                int lower = 0;
                while (e < n && (((b[e] | 32) >= 'a' && (b[e] | 32) <= 'z') || (b[e] >= '0' && b[e] <= '9') || b[e] == '_')) {
                    lower |= b[e] >= 'a' && b[e] <= 'z';
                    e++;
                }
                if (!lower) {
                    *at = i;
                    *len = e - i;
                    return 1;
                }
            }
        }
    }
    return 0;
#undef STARTS
}

/* The variable's name in `$X`, `${X}`, `%X%`, `$env:X`. */
static void var_name(const char *v, size_t n, const char **out, size_t *on) {
    while (n && strchr("%${}", v[0]) && v[0]) {
        v++;
        n--;
    }
    while (n && strchr("%${}", v[n - 1]) && v[n - 1]) n--;
    while (n >= 4 && !memcmp(v, "env:", 4)) {
        v += 4;
        n -= 4;
    }
    *out = v;
    *on = n;
}

/* A path whose first part a shell would have expanded (`~`, `~user`, `$HOME`): refused, as V2
 * takes paths as written. */
static int shorthand(const char *verb, const char *p, size_t n) {
    if (!n) return v2_fail("IOError", "cannot %s '': the path is empty", verb);
    size_t fl = 0;
    while (fl < n && p[fl] != '/' && p[fl] != '\\') fl++;
    Buf write = {0};
    size_t first = fl;
    size_t ul = 0;
    while (ul < n && p[ul] != '/') ul++;
    int user = 0;
    if (!(fl == 1 && p[0] == '~') && ul > 1 && p[0] == '~' && !memchr(p, 0, ul)) {
        char *name = v2_alloc(ul);
        memcpy(name, p + 1, ul - 1);
        name[ul - 1] = 0;
        user = getpwnam(name) != NULL;
        free(name);
    }
    size_t at, len;
    if (fl == 1 && p[0] == '~') {
        if (n == 1) v2_buf_str(&write, "getenv(\"HOME\")");
        else {
            v2_buf_str(&write, "getenv(\"HOME\") + \"");
            v2_buf_add(&write, p + 1, n - 1);
            v2_buf_str(&write, "\"");
        }
    } else if (user) {
        first = ul;
        v2_buf_str(&write, "the path of ");
        v2_buf_add(&write, p + 1, ul - 1);
        v2_buf_str(&write, "'s home folder (what ");
        v2_buf_add(&write, p, ul);
        v2_buf_str(&write, " is in a shell)");
    } else if (unexpanded(p, fl, &at, &len) && at == 0 && len == fl) {
        const char *v;
        size_t vn;
        var_name(p, fl, &v, &vn);
        v2_buf_str(&write, "getenv(\"");
        v2_buf_add(&write, v, vn);
        v2_buf_str(&write, "\") in its place");
    } else
        return 0;
    Buf msg = {0}, hint = {0};
    cannot(&msg, verb, p, n);
    v2_buf_str(&msg, "V2 doesn't expand ");
    v2_buf_add(&msg, p, first);
    v2_buf_str(&msg, " in paths");
    v2_buf_str(&hint, "write ");
    v2_buf_add(&hint, write.p, write.len);
    v2_buf_str(&hint, ", or ./");
    v2_buf_add(&hint, p, first);
    v2_buf_str(&hint, " for a folder that is really named ");
    v2_buf_add(&hint, p, first);
    free(write.p);
    return io_fail(&msg, &hint);
}

/* `f.txt/` names a folder: refused when the name before the slash is a file (or anything but a
 * folder), or, for a write, nothing in a folder that is there (5.10). */
static int slash_after_a_file(const char *verb, const char *p, size_t n) {
    size_t nn = trim_seps(p, n), k, e;
    if (nn == n || !file_name(p, nn, &k, &e)) return 0;
    struct stat st;
    const char *why;
    if (p_stat(p, nn, &st, 1) == 0) {
        if (S_ISDIR(st.st_mode)) return 0;
        why = S_ISREG(st.st_mode) ? "it is a file, not a folder" : "it is not a folder";
    } else {
        size_t pn;
        int folder_there = !parent(p, nn, &pn) ? 0 : (pn == 0 || is_dir_(p, pn));
        if (!strcmp(verb, "write") && p_stat(p, nn, &st, 0) != 0 && folder_there) why = "with the slash at its end it names a folder, which isn't there";
        else return 0;
    }
    Buf msg = {0}, hint = {0};
    cannot(&msg, verb, p, n);
    v2_buf_str(&msg, why);
    v2_buf_fmt(&hint, "leave out the slash at its end: %s(", builtin_name(verb));
    v2_quoted(&hint, p, nn);
    v2_buf_str(&hint, !strcmp(verb, "write") ? ", …)" : ")");
    return io_fail(&msg, &hint);
}

/* -- an OS failure (builtins.rs file_error_hint) ------------------------------------------------ */

/* A write refused because the file is read-only: how to make it writable. */
static int read_only_hint(const char *verb, const char *p, size_t n, int e, Buf *h) {
    if (strcmp(verb, "write") || (e != EACCES && e != EPERM)) return 0;
    struct stat st;
    if (p_stat(p, n, &st, 1) || !S_ISREG(st.st_mode) || (st.st_mode & 0200) || st.st_uid != geteuid()) return 0;
    Buf arg = {0};
    if (n && p[0] == '-') v2_buf_str(&arg, "./");
    v2_buf_add(&arg, p, n);
    int plain = 1;
    for (size_t i = 0; i < arg.len; i++) {
        char c = arg.p[i];
        if (!(((c | 32) >= 'a' && (c | 32) <= 'z') || (c >= '0' && c <= '9') || (c && strchr("._/-+", c)))) plain = 0;
    }
    v2_buf_add(h, "'", 1);
    shown(h, p, n);
    v2_buf_str(h, "' is read-only: make it writable with chmod u+w ");
    if (plain) v2_buf_add(h, arg.p, arg.len);
    else {
        v2_buf_add(h, "'", 1);
        for (size_t i = 0; i < arg.len; i++) {
            if (arg.p[i] == '\'') v2_buf_str(h, "'\\''");
            else v2_buf_add(h, arg.p + i, 1);
        }
        v2_buf_add(h, "'", 1);
    }
    free(arg.p);
    return 1;
}

/* A path holding U+FFFD, which args() and getenv() put where bytes weren't UTF-8. */
static int lossy_hint(const char *p, size_t n, Buf *h) {
    int has = 0;
    for (size_t i = 0; i + 3 <= n && !has; i++) has = !memcmp(p + i, "\xEF\xBF\xBD", 3);
    if (!has) return 0;
    const char *what = NULL;
    int cut;
    for (int i = 0; i < g_argc && !what; i++)
        if (v2_utf8_valid((const uint8_t *)g_argv[i], strlen(g_argv[i]), &cut) != strlen(g_argv[i])) what = "an argument";
    for (char **e = environ; e && *e && !what; e++) {
        const char *eq = (*e)[0] ? strchr(*e + 1, '=') : NULL;
        if (!eq) continue;
        if (v2_utf8_valid((const uint8_t *)eq + 1, strlen(eq + 1), &cut) != strlen(eq + 1)) what = "an environment variable";
    }
    if (!what) return 0;
    v2_buf_fmt(h, "the path holds U+FFFD where %s wasn't UTF-8: rename the file to a UTF-8 name, or use a UTF-8 locale", what);
    return 1;
}

/* Where `path` (without its separators at the end) points when it is a link to a folder. */
static int folder_link(const char *p, size_t n, Buf *to) {
    size_t ln = trim_seps(p, n);
    struct stat st;
    if (!ln || p_stat(p, ln, &st, 0) || !S_ISLNK(st.st_mode) || !is_dir_(p, ln)) return 0;
    Buf raw = {0};
    if (!read_link(p, ln, &raw)) return 0;
    link_target(p, ln, raw.p ? raw.p : "", raw.len, to);
    free(raw.p);
    return 1;
}

/* `cannot VERB 'PATH': WHY`, and the hint that helps; `given` a hint of the caller's (taken). */
static int file_error(const char *verb, const char *p, size_t n, int e, Buf *given) {
    if (link_error(verb, p, n)) {
        if (given) free(given->p);
        return 1;
    }
    Buf hint = {0};
    int has_hint = 0;
    if (given && given->p) {
        hint = *given;
        has_hint = 1;
    } else {
        if (given) free(given->p);
        has_hint = read_only_hint(verb, p, n, e, &hint);
    }
    int dir = is_dir_(p, n), file = is_file_(p, n);
    /* A file where the path goes on, or a folder that isn't there. */
    size_t way = 0, cur = n, pn;
    int in_the_way = 0;
    while (parent(p, cur, &pn)) {
        cur = pn;
        if (pn && exists_(p, pn)) {
            if (is_file_(p, pn)) {
                in_the_way = 1;
                way = pn;
            }
            break;
        }
    }
    size_t dn = 0;
    int no_folder = e == ENOENT && parent(p, n, &dn) && dn && !exists_(p, dn);
    Buf link_to = {0};
    int remove = !strcmp(verb, "remove"), link = remove && folder_link(p, n, &link_to);
    int slash = trim_seps(p, n) < n;
    Buf msg = {0};
    cannot(&msg, verb, p, n);
    if (remove && link && slash) {
        v2_buf_str(&msg, "it is a link to ");
        shown(&msg, link_to.p, link_to.len);
        v2_buf_str(&msg, ", a folder, and remove_file removes files only");
    } else if (remove && link) v2_buf_str(&msg, os_msg(e));
    else if (remove && dir) v2_buf_str(&msg, "it is a folder, and remove_file removes files only");
    else if ((!strcmp(verb, "read") || !strcmp(verb, "write")) && dir) v2_buf_str(&msg, "it is a folder");
    else if (!strcmp(verb, "list") && file) v2_buf_str(&msg, "it is a file, not a folder");
    else if (!strcmp(verb, "create") && file) v2_buf_str(&msg, "a file has that name");
    else if (in_the_way) {
        v2_buf_add(&msg, "'", 1);
        shown(&msg, p, way);
        v2_buf_str(&msg, "' is a file, not a folder");
    } else if (no_folder) {
        v2_buf_str(&msg, "there is no folder '");
        shown(&msg, p, dn);
        v2_buf_add(&msg, "'", 1);
    } else
        v2_buf_str(&msg, os_msg(e));
    free(link_to.p);
    Buf h = {0};
    size_t at, len, k, ke;
    if (has_control(p, n))
        v2_buf_str(&h, "in \"…\", a backslash starts an escape (\\n is a line break, \\t a tab): write Windows paths with / or \\\\, "
                       "as in \"notes/new.txt\"");
    else if (lossy_hint(p, n, &h)) {
    } else if (has_hint) {
        h = hint;
        hint.p = NULL;
    } else if (link && slash) {
        v2_buf_str(&h, "to remove the link alone, leave out the slash at its end: remove_file(");
        v2_quoted(&h, p, trim_seps(p, n));
        v2_buf_str(&h, ")");
    } else if (remove && !link && dir)
        v2_buf_str(&h, "a @py block removes a folder with what is in it: @py(path) { import shutil; shutil.rmtree(path) }");
    else {
        Buf twin = {0};
        int twin_found = 0;
        if (e == ENOENT && file_name(p, n, &k, &ke)) {
            size_t fpn;
            if (parent(p, n, &fpn) && fpn) twin_found = unicode_twin(p, fpn, p + k, ke - k, &twin);
            else twin_found = unicode_twin(".", 1, p + k, ke - k, &twin);
            if (!twin_found) twin_found = folder_twin(p, n, &twin);
        }
        if (twin_found) shown(&h, twin.p, twin.len);
        else if (unexpanded(p, n, &at, &len) && !exists_(p, n)) {
            const char *v;
            size_t vn;
            var_name(p + at, len, &v, &vn);
            v2_buf_str(&h, "V2 doesn't expand ");
            v2_buf_add(&h, p + at, len);
            v2_buf_str(&h, " in paths: write getenv(\"");
            v2_buf_add(&h, v, vn);
            v2_buf_str(&h, "\") in its place");
        } else if (no_folder && !strcmp(verb, "write")) {
            v2_buf_str(&h, "make the folder first, with make_dir(");
            v2_quoted(&h, p, dn);
            v2_buf_str(&h, ")");
        } else if (e == EFBIG)
            v2_buf_str(&h, "the file size limit (ulimit -f) stops it: raise the limit, or write less");
        free(twin.p);
    }
    free(hint.p);
    return io_fail(&msg, &h);
}

/* -- the builtins ------------------------------------------------------------------------------- */

static int path_arg(V v, const char *f, Str **out) {
    if (v.t != T_STR) return v2_fail("TypeError", "%s() argument 'path' must be a str, got %s", f, v2_type_name(v));
    *out = (Str *)v.o;
    return 0;
}

static int bool_param(V v, const char *f, const char *param, int *out) {
    if (v.t != T_BOOL) return v2_fail("TypeError", "%s() argument '%s' must be a bool, got %s", f, param, v2_type_name(v));
    *out = (int)v.i;
    return 0;
}

/* Read fd to its end into b; 0 past `cap` (nothing kept), -errno on a failure, else 1. */
static int read_capped(int fd, size_t cap, Buf *b) {
    char chunk[65536];
    for (;;) {
        ssize_t r = read(fd, chunk, sizeof chunk);
        if (r < 0) {
            if (errno == EINTR) continue;
            return -errno;
        }
        if (r == 0) return 1;
        if (b->len + (size_t)r > cap) {
            b->len = 0;
            return 0;
        }
        v2_buf_add(b, chunk, (size_t)r);
    }
}

/* The bytes at path: 1, 0 past the cap, -errno on a failure. Standard input by any of its
 * names is V2's own stream, as for input(). */
static int read_path(const char *p, size_t n, Buf *b, int *err) {
    size_t cap = read_cap();
    if ((n == 10 && !memcmp(p, "/dev/stdin", 10)) || (n == 9 && !memcmp(p, "/dev/fd/0", 9)) ||
        (n == 15 && !memcmp(p, "/proc/self/fd/0", 15))) {
        v2_stdin_take(b);
        if (b->len > cap) {
            b->len = 0;
            return 0;
        }
        int r = read_capped(0, cap, b);
        if (r < 0) *err = -r;
        return r;
    }
    char *z;
    int e = zpath(p, n, &z);
    if (e) {
        *err = e;
        return -1;
    }
    int fd = open(z, O_RDONLY | O_CLOEXEC);
    e = errno;
    free(z);
    if (fd < 0) {
        *err = e;
        return -1;
    }
    struct stat st;
    if (fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && (uint64_t)st.st_size > (uint64_t)cap) {
        close(fd);
        return 0;
    }
    int r = read_capped(fd, cap, b);
    close(fd);
    if (r < 0) *err = -r;
    return r;
}

static int ends_with(const char *s, const char *end) {
    size_t n = strlen(s), m = strlen(end);
    return n >= m && !strcmp(s + n - m, end);
}

/* read_file(path, binary: false) (5.10). */
int v2b_read_file(V *a, int site, V *out) {
    Str *s;
    if (path_arg(a[0], "read_file", &s) || shorthand("read", s->p, s->len)) return 1;
    int binary;
    if (bool_param(a[1], "read_file", "binary", &binary) || slash_after_a_file("read", s->p, s->len)) return 1;
    Buf b = {0};
    int e = 0, r = read_path(s->p, s->len, &b, &e);
    if (r == 0) {
        free(b.p);
        Buf msg = {0}, hint = {0};
        v2_buf_str(&msg, "cannot read '");
        shown(&msg, s->p, s->len);
        v2_buf_str(&msg, "': it holds more than 1 GiB, the most V2 reads at once: read it in pieces in a block");
        v2_buf_str(&hint, "for its first MiB: @py(path) { open(path, \"rb\").read(1 << 20) }");
        if (is_file_(s->p, s->len))
            v2_buf_str(&hint, "; for its last: @py(path) { f = open(path, \"rb\"); f.seek(-(1 << 20), 2); f.read() }");
        return io_fail(&msg, &hint);
    }
    if (r < 0) {
        free(b.p);
        /* A relative path starts in the folder the program runs in; the file may be next to the
         * script. */
        Buf hint = {0};
        if (e == ENOENT && !(s->len && s->p[0] == '/')) {
            Str *dir = v2_script_dir_of(site);
            Buf beside = {0};
            v2_buf_add(&beside, dir->p, dir->len);
            push(&beside, s->p, s->len);
            if (is_file_(beside.p, beside.len)) {
                v2_buf_str(&hint, "relative paths start in the folder you ran v2 from; for the file next to the script: "
                                  "read_file(f\"${script_dir()}/");
                for (size_t i = 0; i < s->len; i++) v2_buf_add(&hint, s->p[i] == '\\' ? "/" : s->p + i, 1);
                v2_buf_str(&hint, "\")");
            }
            free(beside.p);
            V dv = v2_obj(T_STR, dir);
            v2_rel(&dv);
        }
        return file_error("read", s->p, s->len, e, &hint);
    }
    if (binary) {
        Bytes *by = v2_bytes_new((const uint8_t *)(b.p ? b.p : ""), b.len);
        free(b.p);
        *out = v2_obj(T_BYTES, by);
        return 0;
    }
    const uint8_t *t = (const uint8_t *)(b.p ? b.p : "");
    size_t bom = b.len >= 3 && !memcmp(t, "\xEF\xBB\xBF", 3) ? 3 : 0;
    int cut;
    size_t ok = v2_utf8_valid(t + bom, b.len - bom, &cut);
    if (ok == b.len - bom) {
        Str *str = v2_str_new((const char *)t + bom, b.len - bom);
        free(b.p);
        *out = v2_str(str);
        return 0;
    }
    const char *kind = v2_not_utf8_kind(t, b.len, 1);
    Buf msg = {0}, hint = {0};
    v2_buf_add(&msg, "'", 1);
    shown(&msg, s->p, s->len);
    if (ends_with(kind, "Windows-1252") && v2_cut_utf8(t, bom + ok, cut)) {
        free(b.p);
        v2_buf_str(&msg, "' is UTF-8 but ends inside a character (a program may still be writing it)");
        v2_buf_str(&hint, "read it again once it is written, or without the cut character: @py(path) { open(path, "
                          "encoding=\"utf-8-sig\", errors=\"ignore\", newline=\"\").read() }");
        return io_fail(&msg, &hint);
    }
    free(b.p);
    v2_buf_fmt(&msg, "' is not valid UTF-8: %s", kind);
    if (ends_with(kind, "binary data")) v2_buf_str(&hint, "read it with binary: true");
    else if (!strncmp(kind, "it is UTF-16", 12))
        v2_buf_str(&hint, "save it as UTF-8, or read it in a @py block: @py(path) { open(path, encoding=\"utf-16\").read() }");
    else if (!strncmp(kind, "it is UTF-32", 12))
        v2_buf_str(&hint, "save it as UTF-8, or read it in a @py block: @py(path) { open(path, encoding=\"utf-32\").read() }");
    else v2_buf_fmt(&hint, "save it as UTF-8, or read it in a @py block with %s", v2_code_page_way());
    return io_fail(&msg, &hint);
}

static int write_fd(int fd, const char *p, size_t n) { return v2_write_all(fd, p, n); }

/* write_file(path, data, append: false) (5.10). */
int v2b_write_file(V *a, int site, V *out) {
    (void)site;
    Str *s;
    if (path_arg(a[0], "write_file", &s) || shorthand("write", s->p, s->len)) return 1;
    const char *data;
    size_t dn;
    if (a[1].t == T_STR) {
        data = ((Str *)a[1].o)->p;
        dn = ((Str *)a[1].o)->len;
    } else if (a[1].t == T_BYTES) {
        data = (const char *)((Bytes *)a[1].o)->p;
        dn = ((Bytes *)a[1].o)->len;
    } else {
        const char *hint = NULL;
        if (a[1].t == T_LIST)
            hint = "write one item per line with xs.join(\"\\n\") (read it back with read_file(f).lines()), or the whole list "
                   "with json_stringify(xs)";
        else if (a[1].t == T_DICT) hint = "write it as JSON with json_stringify(d) (read it back with json_parse(read_file(f)))";
        else if (a[1].t == T_INT || a[1].t == T_FLOAT || a[1].t == T_BOOL) hint = "write it as text with str(x)";
        return v2_fail_hint("TypeError", hint, "write_file() argument 'data' must be a str or bytes, got %s", v2_type_name(a[1]));
    }
    int append;
    if (bool_param(a[2], "write_file", "append", &append)) return 1;
    /* V2's own stdout and stderr, written through its own streams (5.10). */
    const char *p = s->p;
    size_t n = s->len;
    if ((n == 11 && !memcmp(p, "/dev/stdout", 11)) || (n == 9 && !memcmp(p, "/dev/fd/1", 9)) ||
        (n == 15 && !memcmp(p, "/proc/self/fd/1", 15))) {
        if (v2_out(data, dn)) return 1;
        *out = V2_NULLV;
        return 0;
    }
    if ((n == 11 && !memcmp(p, "/dev/stderr", 11)) || (n == 9 && !memcmp(p, "/dev/fd/2", 9)) ||
        (n == 15 && !memcmp(p, "/proc/self/fd/2", 15))) {
        int e = v2_errout(data, dn);
        if (e) return v2_fail("IOError", "cannot write to stderr: %s", v2_strerror(e));
        *out = V2_NULLV;
        return 0;
    }
    if (slash_after_a_file("write", p, n)) return 1;
    char *z;
    int e = zpath(p, n, &z);
    if (!e) {
        int fd = open(z, O_WRONLY | O_CREAT | O_CLOEXEC | (append ? O_APPEND : O_TRUNC), 0666);
        e = fd < 0 ? errno : 0;
        free(z);
        if (fd >= 0) {
            e = write_fd(fd, data, dn);
            close(fd);
        }
    }
    if (e) return file_error("write", p, n, e, NULL);
    *out = V2_NULLV;
    return 0;
}

/* exists(path): whether the path's metadata can be read, links followed; never an error. */
int v2b_exists(V *a, int site, V *out) {
    (void)site;
    Str *s;
    if (path_arg(a[0], "exists", &s)) return 1;
    if (!s->len) {
        *out = v2_bool(0);
        return 0;
    }
    if (shorthand("check", s->p, s->len)) return 1;
    size_t nn = trim_seps(s->p, s->len), k, e;
    if (nn < s->len && file_name(s->p, nn, &k, &e)) *out = v2_bool(is_dir_(s->p, nn));
    else *out = v2_bool(exists_(s->p, s->len));
    return 0;
}

static int by_bytes(const void *x, const void *y) {
    Str *a = *(Str *const *)x, *b = *(Str *const *)y;
    size_t n = a->len < b->len ? a->len : b->len;
    int c = memcmp(a->p, b->p, n);
    return c ? c : (a->len > b->len) - (a->len < b->len);
}

/* list_dir(path): the names, sorted by code point. */
int v2b_list_dir(V *a, int site, V *out) {
    (void)site;
    Str *s;
    if (path_arg(a[0], "list_dir", &s) || shorthand("list", s->p, s->len)) return 1;
    char *z;
    int e = zpath(s->p, s->len, &z);
    DIR *d = NULL;
    if (!e) {
        d = opendir(z);
        e = d ? 0 : errno;
        free(z);
    }
    if (e) return file_error("list", s->p, s->len, e, NULL);
    size_t cnt = 0, cap = 16;
    Str **names = v2_alloc(cap * sizeof *names);
    int failed = 0;
    for (;;) {
        errno = 0;
        struct dirent *ent = readdir(d);
        if (!ent) {
            if (errno) {
                failed = errno;
                e = errno;
            }
            break;
        }
        const char *t = ent->d_name;
        if (!strcmp(t, ".") || !strcmp(t, "..")) continue;
        size_t tn = strlen(t);
        int cut;
        if (v2_utf8_valid((const uint8_t *)t, tn, &cut) != tn) {
            Str *l = v2_lossy(t, tn);
            Buf msg = {0}, hint = {0};
            v2_buf_str(&msg, "cannot list '");
            shown(&msg, s->p, s->len);
            v2_buf_str(&msg, "': the name '");
            shown(&msg, l->p, l->len);
            v2_buf_str(&msg, "' is not valid UTF-8 (\xEF\xBF\xBD marks what isn't), and V2's strings are: rename it");
            v2_buf_str(&hint, "to list such names as they are, keep them as bytes in a @py block: @py(d) { import os; "
                              "os.listdir(os.fsencode(d)) }, and open one there with os.path.join(os.fsencode(d), name)");
            V lv = v2_obj(T_STR, l);
            v2_rel(&lv);
            for (size_t i = 0; i < cnt; i++) {
                V nv = v2_obj(T_STR, names[i]);
                v2_rel(&nv);
            }
            free(names);
            closedir(d);
            return io_fail(&msg, &hint);
        }
        if (cnt == cap) names = v2_realloc(names, (cap *= 2) * sizeof *names);
        names[cnt++] = v2_str_new(t, tn);
    }
    closedir(d);
    if (failed) {
        for (size_t i = 0; i < cnt; i++) {
            V nv = v2_obj(T_STR, names[i]);
            v2_rel(&nv);
        }
        free(names);
        return file_error("list", s->p, s->len, e, NULL);
    }
    qsort(names, cnt, sizeof *names, by_bytes);
    List *l = v2_list_new(cnt);
    for (size_t i = 0; i < cnt; i++) v2_list_push(l, v2_str(names[i]));
    free(names);
    *out = v2_obj(T_LIST, l);
    return 0;
}

static int mkdir_(const char *p, size_t n) {
    char *z;
    int e = zpath(p, n, &z);
    if (e) return e;
    e = mkdir(z, 0777) ? errno : 0;
    free(z);
    return e;
}

/* fs::create_dir_all. */
static int create_dir_all(const char *p, size_t n) {
    if (!n) return 0;
    int e = mkdir_(p, n);
    if (!e) return 0;
    if (e != ENOENT) return is_dir_(p, n) ? 0 : e;
    size_t pn;
    if (!parent(p, n, &pn)) return TREE_ERR;
    e = create_dir_all(p, pn);
    if (e) return e;
    e = mkdir_(p, n);
    return !e || is_dir_(p, n) ? 0 : e;
}

/* make_dir(path): with any missing parents; a folder already there is fine. */
int v2b_make_dir(V *a, int site, V *out) {
    (void)site;
    Str *s;
    if (path_arg(a[0], "make_dir", &s) || shorthand("create", s->p, s->len)) return 1;
    int e = create_dir_all(s->p, s->len);
    if (!e && !is_dir_(s->p, s->len)) {
        struct stat st;
        e = p_stat(s->p, s->len, &st, 1);
        if (!e) e = ENOENT;
    }
    if (e) return file_error("create", s->p, s->len, e, NULL);
    *out = V2_NULLV;
    return 0;
}

/* remove_file(path): a file, never a folder; a link, not what it points to. */
int v2b_remove_file(V *a, int site, V *out) {
    (void)site;
    Str *s;
    if (path_arg(a[0], "remove_file", &s) || shorthand("remove", s->p, s->len) || slash_after_a_file("remove", s->p, s->len))
        return 1;
    char *z;
    int e = zpath(s->p, s->len, &z);
    if (!e) {
        e = unlink(z) ? errno : 0;
        free(z);
    }
    if (e) return file_error("remove", s->p, s->len, e, NULL);
    *out = V2_NULLV;
    return 0;
}

/* cwd.join(name).components().collect(): the path exec starts a program by (5.10). */
void v2_joined_path(Buf *out, const char *cwd, const char *name, size_t n) {
    Buf j = {0};
    v2_buf_add(&j, "", 0);
    if (!(n && name[0] == '/')) v2_buf_str(&j, cwd);
    push(&j, name, n);
    It it = {j.p, j.len, 0, 0};
    size_t k, e;
    char kind;
    v2_buf_add(out, "", 0);
    while (next_comp(&it, &k, &e, &kind)) push(out, j.p + k, e - k);
    free(j.p);
}

/* Path::extension of a path's last name: after its last dot, unless that starts the name. */
int v2_extension(const char *s, size_t n, size_t *k, size_t *e) {
    size_t a, b;
    if (!file_name(s, n, &a, &b)) return 0;
    for (size_t i = b; i > a; i--)
        if (s[i - 1] == '.') {
            if (i - 1 == a) return 0;
            *k = i;
            *e = b;
            return 1;
        }
    return 0;
}
