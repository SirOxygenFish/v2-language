/* Errors: raising, traces, fields, did-you-mean and the uncaught report (INTERNALS 2.4, 5.9). */
#include "v2rt.h"

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>

Err *v2_err;

Err *v2_error_new(Str *kind, Str *msg, V data) {
    Err *e = v2_alloc(sizeof(Err));
    e->h = (Obj){1, T_ERROR, 0, 0, 0};
    e->kind = kind;
    e->msg = msg;
    data.konst = 0;
    e->data = data;
    e->cause = V2_NULLV;
    e->hint = NULL;
    e->detail = NULL;
    e->site = -1;
    e->ntrace = 0;
    e->trace = NULL;
    e->x = NULL;
    return e;
}

static int set_err(Err *e) {
    if (v2_err) v2_decref_obj(&v2_err->h);
    v2_err = e;
    return 1;
}

static int vfail(const char *kind, const char *hint, const char *fmt, va_list ap) {
    char small[512];
    va_list cp;
    va_copy(cp, ap);
    int n = vsnprintf(small, sizeof small, fmt, cp);
    va_end(cp);
    Str *msg;
    if (n < (int)sizeof small) {
        msg = v2_str_new(small, (size_t)n);
    } else {
        char *big = v2_alloc((size_t)n + 1);
        vsnprintf(big, (size_t)n + 1, fmt, ap);
        msg = v2_str_new(big, (size_t)n);
        free(big);
    }
    Err *e = v2_error_new(v2_str_cstr(kind), msg, V2_NULLV);
    if (hint) e->hint = v2_str_cstr(hint);
    return set_err(e);
}

void v2_set_error(Err *e) { set_err(e); }

int v2_fail(const char *kind, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfail(kind, NULL, fmt, ap);
    va_end(ap);
    return 1;
}

int v2_fail_hint(const char *kind, const char *hint, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfail(kind, hint, fmt, ap);
    va_end(ap);
    return 1;
}

int v2_fail_at(int site, const char *kind, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfail(kind, NULL, fmt, ap);
    va_end(ap);
    return v2_raise(site);
}

void v2_set_hint(const char *hint) {
    if (v2_err && !v2_err->hint && hint) v2_err->hint = v2_str_cstr(hint);
}

/* The place and trace of an error, the first time it is raised (5.9): the raise site, then each
 * active call's site, innermost first. */
int v2_raise(int site) {
    Err *e = v2_err;
    /* (One the runtime placed, 23.6, keeps its place and frames.) */
    if (!e || e->site >= 0 || site < 0 || (e->x && e->x->file)) return 1;
    e->site = site;
    e->ntrace = v2_ncalls + 1;
    e->trace = v2_alloc((size_t)e->ntrace * sizeof(TraceEnt));
    int loc = site, k = 0;
    for (int i = v2_ncalls - 1; i >= 0; i--) {
        Str *name = v2_calls[i].name;
        if (name) name->h.rc++;
        e->trace[k++] = (TraceEnt){name, loc};
        loc = v2_calls[i].site;
    }
    e->trace[k] = (TraceEnt){NULL, loc};
    return 1;
}

int v2_throw(V *v, int site) {
    Err *e;
    if (v->t == T_ERROR) {
        e = (Err *)v->o;
        v->t = T_NULL;
    } else if (v->t == T_STR) {
        e = v2_error_new(v2_str_cstr("Error"), (Str *)v->o, V2_NULLV);
        v->t = T_NULL;
    } else {
        char msg[96];
        snprintf(msg, sizeof msg, "throw expects an error or a str, got %s", v2_type_name(*v));
        e = v2_error_new(v2_str_cstr("TypeError"), v2_str_cstr(msg), V2_NULLV);
        v2_rel(v);
    }
    set_err(e);
    return v2_raise(site);
}

void v2_frame_text(Buf *b, TraceEnt t) {
    const Site *s = &v2_prog->sites[t.site];
    Str *display = v2_prog->files[s->file].display;
    if (t.name) v2_buf_fmt(b, "%s (%s:%d)", t.name->p, display->p, s->line);
    else v2_buf_fmt(b, "%s:%d", display->p, s->line);
}

void v2_kind_text(Buf *b, Err *e) {
    v2_buf_add(b, e->kind->p, e->kind->len);
    if (e->x && e->x->foreign_type) {
        v2_buf_str(b, ": ");
        v2_buf_add(b, e->x->foreign_type->p, e->x->foreign_type->len);
    }
}

static V opt_str(Str *s) {
    if (!s) return V2_NULLV;
    s->h.rc++;
    return v2_str(s);
}

static const char *const FIELDS[] = {"type", "message", "file", "line", "col", "trace", "data", "lang", "foreign_type", "cause", "hint"};

int v2_error_field(Err *e, Str *name, V *out) {
    const char *n = name->p;
    const Site *s = e->site >= 0 ? &v2_prog->sites[e->site] : NULL;
    /* One from the runtime has its own place, frames and languages' fields (23.6). */
    const ErrX *x = e->x;
    int placed = x && x->file;
    if (!strcmp(n, "type")) { e->kind->h.rc++; v2_put(out, v2_str(e->kind)); }
    else if (!strcmp(n, "message")) { e->msg->h.rc++; v2_put(out, v2_str(e->msg)); }
    else if (!strcmp(n, "file")) {
        if (placed) *out = opt_str(x->file);
        else if (s) { Str *d = v2_prog->files[s->file].display; d->h.rc++; v2_put(out, v2_str(d)); }
        else *out = V2_NULLV;
    } else if (!strcmp(n, "line")) *out = placed ? v2_int(x->line) : s ? v2_int(s->line) : V2_NULLV;
    else if (!strcmp(n, "col")) *out = placed ? v2_int(x->col) : s ? v2_int(s->col) : V2_NULLV;
    else if (!strcmp(n, "trace")) {
        int nf = x && x->nframes >= 0 ? x->nframes : e->ntrace;
        List *l = v2_list_new((size_t)nf);
        for (int i = 0; i < nf; i++) {
            if (x && x->nframes >= 0) {
                v2_list_push(l, opt_str(x->frames[i]));
                continue;
            }
            Buf b = {0};
            v2_frame_text(&b, e->trace[i]);
            v2_list_push(l, v2_str(v2_buf_take(&b)));
        }
        v2_put(out, v2_obj(T_LIST, l));
    } else if (!strcmp(n, "data")) { v2_put(out, e->data); v2_inc(*out); }
    else if (!strcmp(n, "lang")) *out = opt_str(x ? x->lang : NULL);
    else if (!strcmp(n, "foreign_type")) *out = opt_str(x ? x->foreign_type : NULL);
    else if (!strcmp(n, "cause")) { v2_put(out, e->cause); v2_inc(*out); }
    else if (!strcmp(n, "hint")) {
        if (e->hint) { e->hint->h.rc++; v2_put(out, v2_str(e->hint)); }
        else *out = V2_NULLV;
    } else {
        const char *s2 = v2_did_you_mean(n, FIELDS, 11);
        if (s2) return v2_fail("TypeError", "error has no field '%s' — did you mean '%s'?", n, s2);
        return v2_fail("TypeError", "error has no field '%s'", n);
    }
    return 0;
}

/* -- did-you-mean (5.9) -------------------------------------------------------------------------- */

void v2_case(const char *s, size_t n, int upper, Buf *out);
uint32_t v2_utf8_next(const char *s, size_t n, size_t *i);
uint32_t *v2_nfd(const char *s, size_t len, size_t *n);

typedef struct Cps {
    uint32_t *p;
    size_t n;
} Cps;

static Cps decode(const char *s, size_t len) {
    Cps c = {v2_alloc((len + 1) * sizeof(uint32_t)), 0};
    size_t i = 0;
    while (i < len) c.p[c.n++] = v2_utf8_next(s, len, &i);
    return c;
}

/* s.to_lowercase() as code points */
static Cps lower(const char *s, size_t len) {
    Buf b = {0};
    v2_case(s, len, 0, &b);
    Cps c = decode(b.p ? b.p : "", b.len);
    free(b.p);
    return c;
}

/* The name as a keyboard without its accents types it: NFD without U+0300 to U+036F,
 * lowercased, ß as ss and ı as i. */
static Cps folded(const char *s, size_t len) {
    size_t n;
    uint32_t *d = v2_nfd(s, len, &n);
    Buf b = {0};
    for (size_t i = 0; i < n; i++) {
        if (d[i] >= 0x300 && d[i] <= 0x36F) continue;
        Buf one = {0};
        char t[4];
        size_t k = 0;
        uint32_t c = d[i];
        if (c < 0x80) t[k++] = (char)c;
        else if (c < 0x800) { t[k++] = (char)(0xC0 | (c >> 6)); t[k++] = (char)(0x80 | (c & 0x3F)); }
        else if (c < 0x10000) { t[k++] = (char)(0xE0 | (c >> 12)); t[k++] = (char)(0x80 | ((c >> 6) & 0x3F)); t[k++] = (char)(0x80 | (c & 0x3F)); }
        else { t[k++] = (char)(0xF0 | (c >> 18)); t[k++] = (char)(0x80 | ((c >> 12) & 0x3F)); t[k++] = (char)(0x80 | ((c >> 6) & 0x3F)); t[k++] = (char)(0x80 | (c & 0x3F)); }
        /* char::to_lowercase, one char at a time (no final sigma) */
        if (c == 0x3A3) v2_buf_str(&one, "\xCF\x83");
        else v2_case(t, k, 0, &one);
        v2_buf_add(&b, one.p, one.len);
        free(one.p);
    }
    free(d);
    Cps out = {v2_alloc((b.len * 2 + 1) * sizeof(uint32_t)), 0};
    size_t i = 0;
    while (i < b.len) {
        uint32_t c = v2_utf8_next(b.p, b.len, &i);
        if (c == 0xDF) {
            out.p[out.n++] = 's';
            out.p[out.n++] = 's';
        } else {
            out.p[out.n++] = c == 0x131 ? 'i' : c;
        }
    }
    free(b.p);
    return out;
}

static int is_ascii(const char *s, size_t len) {
    for (size_t i = 0; i < len; i++)
        if ((unsigned char)s[i] >= 0x80) return 0;
    return 1;
}

static int cps_eq(Cps a, Cps b) { return a.n == b.n && (a.n == 0 || memcmp(a.p, b.p, a.n * sizeof(uint32_t)) == 0); }

/* Optimal string alignment distance if it is at most `limit`, else `limit + 1`: only the cells
 * within `limit` of the diagonal, three rows (error.rs's `osa`). */
static size_t osa(const uint32_t *a, size_t n, const uint32_t *b, size_t m, size_t limit) {
    if ((n > m ? n - m : m - n) > limit) return limit + 1;
    const size_t far = SIZE_MAX / 2;
    size_t *block = v2_alloc((m + 1) * sizeof(size_t) * 3), *before = block, *prev = block + (m + 1), *cur = prev + (m + 1);
    for (size_t j = 0; j <= m; j++) before[j] = prev[j] = cur[j] = far;
    for (size_t j = 0; j <= m && j <= limit; j++) prev[j] = j;
    size_t r = limit + 1;
    for (size_t i = 1; i <= n; i++) {
        size_t lo = i > limit ? i - limit : 1, hi = i + limit < m ? i + limit : m;
        cur[lo - 1] = lo == 1 ? i : far;
        size_t least = cur[lo - 1];
        for (size_t j = lo; j <= hi; j++) {
            size_t cost = a[i - 1] != b[j - 1];
            size_t v = prev[j] + 1;
            if (cur[j - 1] + 1 < v) v = cur[j - 1] + 1;
            if (prev[j - 1] + cost < v) v = prev[j - 1] + cost;
            if (i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] && before[j - 2] + 1 < v) v = before[j - 2] + 1;
            cur[j] = v;
            if (v < least) least = v;
        }
        if (hi < m) cur[hi + 1] = far;
        if (least > limit) goto done;
        size_t *t = before;
        before = prev;
        prev = cur;
        cur = t;
    }
    r = prev[m] < limit + 1 ? prev[m] : limit + 1;
done:
    free(block);
    return r;
}

static int starts_with(Cps a, Cps p) { return p.n <= a.n && (p.n == 0 || memcmp(a.p, p.p, p.n * sizeof(uint32_t)) == 0); }

/* The closest candidate (5.9): within 1 for a name of up to 5 chars, else min(3, (len + 2) / 3);
 * ties to one that starts with the name, then the first; one that is the name without its accents
 * counts as 0; one that is the name in another Unicode form is never suggested. */
int v2_did_you_mean_n(const char *name, size_t nlen, const char *const *cands, const size_t *lens, int count) {
    Cps target = lower(name, nlen);
    size_t tn = target.n;
    size_t limit = tn <= 5 ? 1 : ((tn + 2) / 3 < 3 ? (tn + 2) / 3 : 3);
    int ascii = is_ascii(name, nlen);
    Cps plain = {0}, composed = {0};
    int best = -1;
    size_t bd = 0;
    for (int k = 0; k < count; k++) {
        const char *c = cands[k];
        size_t clen = lens[k];
        if (clen == nlen && memcmp(c, name, nlen) == 0) continue;
        int both = ascii && is_ascii(c, clen);
        if (!both) {
            if (!composed.p) composed.p = v2_nfd(name, nlen, &composed.n);
            Cps cn = {0};
            cn.p = v2_nfd(c, clen, &cn.n);
            int same = cps_eq(cn, composed);
            free(cn.p);
            if (same) continue;
        }
        if (both && (clen > tn ? clen - tn : tn - clen) > limit) continue;
        Cps cand = lower(c, clen);
        int accents = 0;
        if (!both) {
            if (!plain.p) plain = folded(name, nlen);
            Cps fc = folded(c, clen);
            accents = cps_eq(fc, plain);
            free(fc.p);
        }
        size_t d = accents ? 0 : osa(target.p, tn, cand.p, cand.n, limit);
        int prefix = starts_with(cand, target);
        int better = best < 0 || d < bd;
        if (best >= 0 && d == bd && prefix) {
            Cps bl = lower(cands[best], lens[best]);
            better = !starts_with(bl, target);
            free(bl.p);
        }
        size_t longer = tn > cand.n ? tn : cand.n;
        if (d <= limit && d < longer && better) {
            best = k;
            bd = d;
        }
        free(cand.p);
    }
    free(target.p);
    free(plain.p);
    free(composed.p);
    return best;
}

const char *v2_did_you_mean(const char *name, const char *const *cands, int count) {
    size_t *lens = v2_alloc(((size_t)count + 1) * sizeof(size_t));
    for (int k = 0; k < count; k++) lens[k] = strlen(cands[k]);
    int best = v2_did_you_mean_n(name, strlen(name), cands, lens, count);
    free(lens);
    return best < 0 ? NULL : cands[best];
}

int v2_fail_str(const char *kind, Str *msg) {
    return set_err(v2_error_new(v2_str_cstr(kind), msg, V2_NULLV));
}

/* -- the uncaught report (2.4) ----------------------------------------------------------------- */

/* Rust's str::lines: split at \n, a \r before it dropped, no last empty line. */
static int next_line(const char **p, const char *end, const char **ls, size_t *ln) {
    if (*p >= end) return 0;
    const char *nl = memchr(*p, '\n', (size_t)(end - *p));
    const char *e = nl ? nl : end;
    *ls = *p;
    *ln = (size_t)(e - *p);
    if (nl && *ln && (*ls)[*ln - 1] == '\r') (*ln)--;
    *p = nl ? nl + 1 : end;
    return 1;
}

static int same_ent(TraceEnt a, TraceEnt b) {
    if ((a.name == NULL) != (b.name == NULL)) return 0;
    if (a.name && strcmp(a.name->p, b.name->p)) return 0;
    const Site *x = &v2_prog->sites[a.site], *y = &v2_prog->sites[b.site];
    return x->file == y->file && x->line == y->line;
}

typedef struct Line {
    char *text;
    size_t count;
} Line;

/* Frame i of an error's trace: its calls here (trace), or its texts from the runtime (texts). */
static int same_frame(const TraceEnt *trace, Str *const *texts, int a, int b) {
    if (!texts) return same_ent(trace[a], trace[b]);
    return texts[a]->len == texts[b]->len && !memcmp(texts[a]->p, texts[b]->p, texts[a]->len);
}

static void put_frame(Buf *b, const TraceEnt *trace, Str *const *texts, int i) {
    if (texts) v2_shown_text(b, texts[i]->p, texts[i]->len);
    else v2_frame_text(b, trace[i]);
}

static void render_frames(Buf *out, const TraceEnt *trace, Str *const *texts, int n, const char *indent) {
    Line *lines = v2_alloc(((size_t)n * 2 + 1) * sizeof(Line));
    int nl = 0, i = 0;
    while (i < n) {
        int bp = 0, br = 0;
        for (int period = 1; period <= 4; period++) {
            if (i + period > n) break;
            int reps = 1;
            for (;;) {
                int s = i + reps * period;
                if (s + period > n) break;
                int same = 1;
                for (int k = 0; k < period && same; k++) same = same_frame(trace, texts, s + k, i + k);
                if (!same) break;
                reps++;
            }
            if (reps >= 3 && (!bp || period * reps > bp * br)) {
                bp = period;
                br = reps;
            }
        }
        if (bp) {
            for (int k = 0; k < bp; k++) {
                Buf b = {0};
                v2_buf_str(&b, "at ");
                put_frame(&b, trace, texts, i + k);
                lines[nl++] = (Line){b.p, 1};
            }
            Buf b = {0};
            if (bp == 1) v2_buf_fmt(&b, "... the frame above repeated %d more times", br - 1);
            else v2_buf_fmt(&b, "... the %d frames above repeated %d more times", bp, br - 1);
            lines[nl++] = (Line){b.p, (size_t)(bp * (br - 1))};
            i += bp * br;
        } else {
            Buf b = {0};
            v2_buf_str(&b, "at ");
            put_frame(&b, trace, texts, i);
            lines[nl++] = (Line){b.p, 1};
            i++;
        }
    }
    if (nl > 100) {
        size_t omitted = 0;
        for (int k = 50; k < nl - 20; k++) omitted += lines[k].count;
        for (int k = 0; k < 50; k++) v2_buf_fmt(out, "%s%s\n", indent, lines[k].text);
        v2_buf_fmt(out, "%s... %zu frames omitted\n", indent, omitted);
        for (int k = nl - 20; k < nl; k++) v2_buf_fmt(out, "%s%s\n", indent, lines[k].text);
    } else {
        for (int k = 0; k < nl; k++) v2_buf_fmt(out, "%s%s\n", indent, lines[k].text);
    }
    for (int k = 0; k < nl; k++) free(lines[k].text);
    free(lines);
}

/* v2_kind_text as the report shows it: a type is any text. */
static void shown_kind(Buf *out, Err *e) {
    Buf kind = {0};
    v2_kind_text(&kind, e);
    v2_shown_path(out, kind.p, kind.len);
    free(kind.p);
}

void v2_report(Err *e) {
    Buf out = {0};
    const char *p = e->msg->p, *end = p + e->msg->len, *ls = "";
    size_t ln = 0;
    next_line(&p, end, &ls, &ln);
    /* One from the runtime has its own place and frames (23.6). */
    const ErrX *x = e->x;
    if (e->site >= 0 || (x && x->file)) {
        const Site *s = e->site >= 0 ? &v2_prog->sites[e->site] : NULL;
        int placed = x && x->file;
        const char *text = placed ? x->text->p : s->text;
        int pad = placed ? x->pad : s->pad;
        if (placed) v2_buf_fmt(&out, "%s:%d:%d: ", x->file->p, x->line, x->col);
        else v2_buf_fmt(&out, "%s:%d:%d: ", v2_prog->files[s->file].display->p, s->line, s->col);
        shown_kind(&out, e);
        v2_buf_str(&out, ": ");
        v2_shown_text(&out, ls, ln);
        v2_buf_str(&out, "\n");
        v2_buf_str(&out, "    ");
        v2_buf_str(&out, text);
        v2_buf_str(&out, "\n    ");
        for (int k = 0; k < pad; k++) v2_buf_str(&out, " ");
        v2_buf_str(&out, "^\n");
    } else {
        v2_buf_str(&out, "v2: ");
        shown_kind(&out, e);
        v2_buf_str(&out, ": ");
        v2_shown_text(&out, ls, ln);
        v2_buf_str(&out, "\n");
    }
    while (next_line(&p, end, &ls, &ln)) {
        v2_buf_str(&out, "    ");
        v2_shown_text(&out, ls, ln);
        v2_buf_str(&out, "\n");
    }
    if (e->detail) v2_shown_text(&out, e->detail->p, e->detail->len);
    if (e->hint) {
        v2_buf_str(&out, "  hint: ");
        v2_shown_text(&out, e->hint->p, e->hint->len);
        v2_buf_str(&out, "\n");
    }
    if (x && x->nframes >= 0) render_frames(&out, NULL, x->frames, x->nframes, "  ");
    else if (e->site >= 0) render_frames(&out, e->trace, NULL, e->ntrace, "  ");
    V cause = e->cause;
    for (int k = 0; k < 8 && cause.t == T_ERROR; k++) {
        Err *c = (Err *)cause.o;
        const char *q = c->msg->p, *qe = q + c->msg->len, *cl = "";
        size_t cn = 0;
        next_line(&q, qe, &cl, &cn);
        v2_buf_str(&out, "  caused by: ");
        shown_kind(&out, c);
        v2_buf_str(&out, ": ");
        v2_shown_text(&out, cl, cn);
        v2_buf_str(&out, "\n");
        if (c->x && c->x->nframes >= 0) render_frames(&out, NULL, c->x->frames, c->x->nframes, "    ");
        else if (c->site >= 0) render_frames(&out, c->trace, NULL, c->ntrace, "    ");
        cause = c->cause;
    }
    v2_report_text(out.p, out.len);
    free(out.p);
}
