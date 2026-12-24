/* Equality, ordering, operators (INTERNALS 5.2, 5.3). */
#include "v2rt.h"

#include <math.h>
#include <stdio.h>
#include <stdlib.h>

#define MAX_VALUE_DEPTH 1000
#define TWO_63 9223372036854775808.0
#define MAX_ITEMS 100000000ULL

static int too_deep(void) { return v2_fail("RecursionError", "value nested too deeply (or cyclic)"); }

/* -- equality (5.2) ------------------------------------------------------------------------------ */

static int int_float_eq(int64_t i, double f) {
    return f == trunc(f) && f >= -TWO_63 && f < TWO_63 && (int64_t)f == i;
}

int v2_same_at(const V *a, const V *b) {
    if (a->t != b->t) {
        if (a->t == T_INT && b->t == T_FLOAT) return int_float_eq(a->i, b->f);
        if (a->t == T_FLOAT && b->t == T_INT) return int_float_eq(b->i, a->f);
        return a->t == T_EMPTY || b->t == T_EMPTY ? -1 : 0;
    }
    switch (a->t) {
    case T_NULL: return 1;
    case T_BOOL:
    case T_INT: return a->i == b->i;
    case T_FLOAT: return a->f == b->f;
    case T_STR: return v2_is_text(a, (Str *)b->o);
    }
    return -1;
}

static int eq_at(V a, V b, int depth, int *out) {
    *out = v2_same_at(&a, &b);
    if (*out >= 0) return 0;
    /* The same object of a language, however it came (11.6): the runtime knows. */
    if (V2_FOREIGN(a)) {
        *out = a.o == b.o || v2_foreign_eq(a, b);
        return 0;
    }
    switch (a.t) {
    case T_BYTES: {
        Bytes *x = (Bytes *)a.o, *y = (Bytes *)b.o;
        *out = x->len == y->len && (x->len == 0 || memcmp(x->p, y->p, x->len) == 0);
        return 0;
    }
    case T_LIST: {
        List *x = (List *)a.o, *y = (List *)b.o;
        if (x == y) { *out = 1; return 0; }
        if (depth >= MAX_VALUE_DEPTH) return too_deep();
        if (x->len != y->len) { *out = 0; return 0; }
        for (size_t i = 0; i < x->len; i++) {
            int e;
            V p = x->items[i], q = y->items[i];
            if (p.t == T_INT && q.t == T_INT && p.i == q.i) continue;
            if (eq_at(p, q, depth + 1, &e)) return 1;
            if (!e) { *out = 0; return 0; }
        }
        *out = 1;
        return 0;
    }
    case T_DICT: {
        Dict *x = (Dict *)a.o, *y = (Dict *)b.o;
        if (x == y) { *out = 1; return 0; }
        if (depth >= MAX_VALUE_DEPTH) return too_deep();
        if (x->n != y->n) { *out = 0; return 0; }
        for (size_t i = 0; i < x->used; i++) {
            if (!x->e[i].k) continue;
            V *q = v2_dict_get(y, x->e[i].k->p, x->e[i].k->len);
            int e = 0;
            if (q && eq_at(x->e[i].v, *q, depth + 1, &e)) return 1;
            if (!q || !e) { *out = 0; return 0; }
        }
        *out = 1;
        return 0;
    }
    case T_FUNC: {
        Func *x = (Func *)a.o, *y = (Func *)b.o;
        *out = x == y || (x->bi && x->bi == y->bi);
        return 0;
    }
    case T_ERROR: {
        /* Two the runtime a program with blocks carries gave (23.6): one error there is one. */
        Err *x = (Err *)a.o, *y = (Err *)b.o;
        *out = x == y || (V2_CARRY && x->x && y->x && x->x->id && y->x->id && v2_errx_eq(x->x, y->x));
        return 0;
    }
    default: *out = a.o == b.o; return 0;
    }
}

int v2_eq(V a, V b, int *out) { return eq_at(a, b, 0, out); }

/* -- ordering (5.2) ------------------------------------------------------------------------------ */

/* -1, 0, 1, or 2 when f is NaN. */
static int cmp_int_float(int64_t i, double f) {
    if (isnan(f)) return 2;
    if (f >= TWO_63) return -1;
    if (f < -TWO_63) return 1;
    double t = trunc(f);
    int64_t ti = (int64_t)t;
    if (i < ti) return -1;
    if (i > ti) return 1;
    double frac = f - t;
    return frac > 0 ? -1 : frac < 0 ? 1 : 0;
}

static int text_and_number(V a, V b) {
    int an = a.t == T_INT || a.t == T_FLOAT, bn = b.t == T_INT || b.t == T_FLOAT;
    return (a.t == T_STR && bn) || (an && b.t == T_STR);
}

int v2_order_text(const Str *a, const Str *b) {
    int c = memcmp(a->p, b->p, a->len < b->len ? a->len : b->len);
    return c ? c : (a->len > b->len) - (a->len < b->len);
}

int v2_order(V a, V b, const char *op, int *out) {
    if (a.t == T_INT && b.t == T_INT) *out = a.i < b.i ? -1 : a.i > b.i;
    else if (a.t == T_FLOAT && b.t == T_FLOAT) *out = isnan(a.f) || isnan(b.f) ? 2 : a.f < b.f ? -1 : a.f > b.f;
    else if (a.t == T_INT && b.t == T_FLOAT) *out = cmp_int_float(a.i, b.f);
    else if (a.t == T_FLOAT && b.t == T_INT) {
        int c = cmp_int_float(b.i, a.f);
        *out = c == 2 ? 2 : -c;
    } else if (a.t == T_STR && b.t == T_STR) {
        int c = v2_order_text((Str *)a.o, (Str *)b.o);
        *out = (c > 0) - (c < 0);
    } else if (V2_HANDLE(a) || V2_HANDLE(b)) {
        char example[32];
        snprintf(example, sizeof example, "h %s x", op);
        return v2_operand_fail(a, b, example, "cannot compare %s and %s with '%s'", v2_type_name(a), v2_type_name(b), op);
    } else {
        const char *hint = text_and_number(a, b) ? " — to compare text such as input() gives with a number, convert it: int(x) or float(x)" : "";
        return v2_fail("TypeError", "cannot compare %s and %s with '%s'%s", v2_type_name(a), v2_type_name(b), op, hint);
    }
    return 0;
}

/* -- arithmetic (5.3) --------------------------------------------------------------------------- */

static const char *OPS[] = {"+", "-", "*", "/", "%", "**", "==", "!=", "<", ">", "<=", ">=", "in", "not in"};

static int unsupported(const char *op, V a, V b) {
    const char *extra = "";
    int seq_a = a.t == T_STR || a.t == T_LIST || a.t == T_BYTES, seq_b = b.t == T_STR || b.t == T_LIST || b.t == T_BYTES;
    if (V2_HANDLE(a) || V2_HANDLE(b)) {
        char example[32];
        snprintf(example, sizeof example, "h %s 1", op);
        return v2_operand_fail(a, b, example, "unsupported operand types for %s: '%s' and '%s'", op, v2_type_name(a), v2_type_name(b));
    }
    if (a.t == T_NULL || b.t == T_NULL) {
        /* where the null came from is the caller's to say */
    } else if (!strcmp(op, "*") && ((seq_a && b.t == T_FLOAT) || (a.t == T_FLOAT && seq_b))) {
        extra = " — repeat with a whole number, as in \"ab\" * 2";
    } else if (!strcmp(op, "+") && a.t == T_LIST && b.t != T_LIST) {
        extra = " — add an item with xs.push(x), or join lists with xs + [x]";
    } else if (!strcmp(op, "+") && a.t == T_DICT && b.t == T_DICT) {
        extra = " — to merge two dicts, copy and set keys: let c = a.copy(), then for k, v in b { c[k] = v }";
    } else if (!strcmp(op, "+") && (a.t == T_STR || b.t == T_STR)) {
        extra = " — to join text, use \"...${x}\" or str(x); to count with text such as input() gives, convert it: int(x) or float(x)";
    } else if (text_and_number(a, b)) {
        extra = " — to count with text such as input() gives, convert it: int(x) or float(x)";
    }
    return v2_fail("TypeError", "unsupported operand types for %s: '%s' and '%s'%s", op, v2_type_name(a), v2_type_name(b), extra);
}

static int overflow(const char *op) { return v2_fail("ValueError", "integer overflow in '%s'", op); }

static int num(V v, double *x) {
    if (v.t == T_INT) { *x = (double)v.i; return 1; }
    if (v.t == T_FLOAT) { *x = v.f; return 1; }
    return 0;
}

static int repeat_capacity(size_t len, int64_t count, uint64_t limit, const char *unit, const char *most, size_t *n) {
    if (count <= 0) { *n = 0; return 0; }
    unsigned __int128 m = (unsigned __int128)len * (uint64_t)count;
    if (m > (unsigned __int128)SIZE_MAX) return v2_fail("ValueError", "repetition result too large");
    if ((uint64_t)m > limit) return v2_fail("ValueError", "repetition result too large: %llu %s (%s at most)", (unsigned long long)m, unit, most);
    *n = (size_t)m;
    return 0;
}

/* The first n of the `all` bytes at p, again and again up to the end: twice as many each time. */
static void repeat(void *p, size_t n, size_t all) {
    for (size_t more; n < all; n += more) {
        more = n < all - n ? n : all - n;
        memcpy((char *)p + n, p, more);
    }
}

static int repeat_str(Str *s, int64_t count, V *out) {
    size_t n;
    if (repeat_capacity(s->len, count, (uint64_t)1 << 30, "bytes of text", "1 GiB", &n)) return 1;
    Str *r = v2_str_try(n);
    if (!r) return v2_fail("ValueError", "repetition result too large");
    if (s->len == 1) {
        memset(r->p, s->p[0], n);
    } else if (n) {
        memcpy(r->p, s->p, s->len);
        repeat(r->p, s->len, n);
    }
    v2_put(out, v2_str(r));
    return 0;
}

static int repeat_list(List *l, int64_t count, V *out) {
    size_t n;
    if (repeat_capacity(l->len, count, MAX_ITEMS, "items", "100000000", &n)) return 1;
    List *r = v2_list_try(n);
    if (!r) return v2_fail("ValueError", "repetition result too large");
    for (size_t i = 0; n && i < l->len; i++) {
        r->items[i] = l->items[i];
        if (V2_ISOBJ(r->items[i].t)) r->items[i].o->rc += count;
    }
    if (n) repeat(r->items, l->len * sizeof(V), n * sizeof(V));
    r->len = n;
    v2_put(out, v2_obj(T_LIST, r));
    return 0;
}

double v2_fmod(double a, double b) {
    double r = fmod(a, b);
    if (r == 0.0) return copysign(0.0, b);
    if ((r < 0.0) != (b < 0.0)) return r + b;
    return r;
}

double v2_fpow(double x, double y) { return pow(x, y); }

static int int_pow(int64_t base, int64_t exp, V *out) {
    if (exp < 0) {
        if (base == 0) return v2_fail("ValueError", "division by zero");
        v2_put(out, v2_float(pow((double)base, (double)exp)));
        return 0;
    }
    if (exp > 4294967295LL) {
        if (base == 0 || base == 1) { v2_put(out, v2_int(base)); return 0; }
        if (base == -1) { v2_put(out, v2_int(exp % 2 == 0 ? 1 : -1)); return 0; }
        return overflow("**");
    }
    int64_t r = 1, b = base;
    uint64_t e = (uint64_t)exp;
    /* checked_pow: square and multiply, failing on any overflow on the way */
    while (e) {
        if (e & 1) {
            if (__builtin_mul_overflow(r, b, &r)) return overflow("**");
        }
        e >>= 1;
        if (e && __builtin_mul_overflow(b, b, &b)) return overflow("**");
    }
    v2_put(out, v2_int(r));
    return 0;
}

static int contains(V y, V x, int *out);

/* a op b, borrowed; the result in *r. */
static int binop(int op, V a, V b, V *r) {
    double x, y;
    switch (op) {
    case OP_ADD:
        if (a.t == T_INT && b.t == T_INT) {
            int64_t s;
            if (__builtin_add_overflow(a.i, b.i, &s)) return overflow("+");
            v2_put(r, v2_int(s));
            return 0;
        }
        if (a.t == T_STR && b.t == T_STR) {
            Str *p = (Str *)a.o, *q = (Str *)b.o;
            Str *s = v2_str_alloc(p->len + q->len);
            s->chars = p->chars >= 0 && q->chars >= 0 ? p->chars + q->chars : -1;
            memcpy(s->p, p->p, p->len);
            memcpy(s->p + p->len, q->p, q->len);
            v2_put(r, v2_str(s));
            return 0;
        }
        if (a.t == T_BYTES && b.t == T_BYTES) {
            Bytes *p = (Bytes *)a.o, *q = (Bytes *)b.o;
            Bytes *s = v2_bytes_alloc(p->len + q->len);
            if (p->len) memcpy(s->p, p->p, p->len);
            if (q->len) memcpy(s->p + p->len, q->p, q->len);
            v2_put(r, v2_obj(T_BYTES, s));
            return 0;
        }
        if (a.t == T_LIST && b.t == T_LIST) {
            List *p = (List *)a.o, *q = (List *)b.o;
            size_t pl = p->len, ql = q->len;
            List *l = v2_list_new(pl + ql);
            for (size_t i = 0; i < pl; i++) { v2_inc(p->items[i]); l->items[l->len++] = p->items[i]; }
            for (size_t i = 0; i < ql; i++) { v2_inc(q->items[i]); l->items[l->len++] = q->items[i]; }
            v2_put(r, v2_obj(T_LIST, l));
            return 0;
        }
        if (num(a, &x) && num(b, &y)) { v2_put(r, v2_float(x + y)); return 0; }
        return unsupported("+", a, b);
    case OP_SUB:
        if (a.t == T_INT && b.t == T_INT) {
            int64_t s;
            if (__builtin_sub_overflow(a.i, b.i, &s)) return overflow("-");
            v2_put(r, v2_int(s));
            return 0;
        }
        if (num(a, &x) && num(b, &y)) { v2_put(r, v2_float(x - y)); return 0; }
        return unsupported("-", a, b);
    case OP_MUL:
        if (a.t == T_INT && b.t == T_INT) {
            int64_t s;
            if (__builtin_mul_overflow(a.i, b.i, &s)) return overflow("*");
            v2_put(r, v2_int(s));
            return 0;
        }
        if (a.t == T_STR && b.t == T_INT) return repeat_str((Str *)a.o, b.i, r);
        if (a.t == T_INT && b.t == T_STR) return repeat_str((Str *)b.o, a.i, r);
        if (a.t == T_LIST && b.t == T_INT) return repeat_list((List *)a.o, b.i, r);
        if (a.t == T_INT && b.t == T_LIST) return repeat_list((List *)b.o, a.i, r);
        if (num(a, &x) && num(b, &y)) { v2_put(r, v2_float(x * y)); return 0; }
        return unsupported("*", a, b);
    case OP_DIV:
        if (num(a, &x) && num(b, &y)) {
            if (y == 0.0) return v2_fail("ValueError", "division by zero");
            v2_put(r, v2_float(x / y));
            return 0;
        }
        return unsupported("/", a, b);
    case OP_REM:
        if (a.t == T_INT && b.t == T_INT) {
            if (b.i == 0) return v2_fail("ValueError", "division by zero");
            int64_t m = b.i == -1 ? 0 : a.i % b.i;
            if (m != 0 && ((m < 0) != (b.i < 0))) m += b.i;
            v2_put(r, v2_int(m));
            return 0;
        }
        if (num(a, &x) && num(b, &y)) {
            if (y == 0.0) return v2_fail("ValueError", "division by zero");
            v2_put(r, v2_float(v2_fmod(x, y)));
            return 0;
        }
        return unsupported("%", a, b);
    case OP_POW:
        if (a.t == T_INT && b.t == T_INT) return int_pow(a.i, b.i, r);
        if (num(a, &x) && num(b, &y)) {
            if (x == 0.0 && y < 0.0) return v2_fail("ValueError", "division by zero");
            v2_put(r, v2_float(pow(x, y)));
            return 0;
        }
        return unsupported("**", a, b);
    case OP_EQ:
    case OP_NE: {
        int e;
        if (v2_eq(a, b, &e)) return 1;
        v2_put(r, v2_bool(op == OP_EQ ? e : !e));
        return 0;
    }
    case OP_LT:
    case OP_GT:
    case OP_LE:
    case OP_GE: {
        int c;
        if (v2_order(a, b, OPS[op], &c)) return 1;
        int res = op == OP_LT ? c == -1 : op == OP_GT ? c == 1 : op == OP_LE ? (c == -1 || c == 0) : (c == 1 || c == 0);
        v2_put(r, v2_bool(res));
        return 0;
    }
    case OP_IN:
    case OP_NOTIN: {
        int c;
        if (contains(b, a, &c)) return 1;
        v2_put(r, v2_bool(op == OP_IN ? c : !c));
        return 0;
    }
    }
    return 0;
}

int v2_binop(int op, V *a, V *b, int site, int ha, int hb, V *out) {
    V r;
    if (binop(op, *a, *b, &r)) {
        /* `doppelt(4) + 1` with a doppelt that has no return: where the null came from (5.3) */
        if (a->t == T_NULL || b->t == T_NULL) {
            int h = a->t == T_NULL ? ha : hb;
            if (h >= 0) v2_set_hint(v2_prog->hints[h]);
        }
        v2_rel(a);
        v2_rel(b);
        return v2_raise(site);
    }
    v2_rel(a);
    v2_rel(b);
    v2_put(out, r);
    return 0;
}

int v2_same_text(V *a, V *b) {
    int same = v2_is_text(a, (Str *)b->o);
    v2_rel(a);
    v2_rel(b);
    return same;
}

int v2_overflow(int op, int site) {
    overflow(OPS[op]);
    return v2_raise(site);
}

int v2_by_zero(int site) {
    v2_fail("ValueError", "division by zero");
    return v2_raise(site);
}

int v2_neg(V *a, int site, V *out) {
    if (a->t == T_INT) {
        if (a->i == INT64_MIN) {
            overflow("-");
            return v2_raise(site);
        }
        v2_put(out, v2_int(-a->i));
        return 0;
    }
    if (a->t == T_FLOAT) {
        v2_put(out, v2_float(-a->f));
        return 0;
    }
    if (V2_HANDLE(*a)) v2_handle_fail(*a, "-h", "-h", "-h", "bad operand type for unary -: '%s'", v2_type_name(*a));
    else v2_fail("TypeError", "bad operand type for unary -: '%s'", v2_type_name(*a));
    v2_rel(a);
    return v2_raise(site);
}

/* -- membership (5.3) --------------------------------------------------------------------------- */

static int in_text(const Str *x, const Str *y) {
    if (x->len == 1) return memchr(y->p, x->p[0], y->len) != NULL;
    return x->len == 0 || (x->len <= y->len && memmem(y->p, y->len, x->p, x->len) != NULL);
}

int v2_in_at(const V *x, const V *y) {
    switch (y->t) {
    case T_LIST: {
        const List *l = (const List *)y->o;
        int e = 0;
        for (size_t i = 0; i < l->len && !e; i++) e = v2_same_at(&l->items[i], x);
        return e;
    }
    case T_DICT: return x->t == T_STR && v2_dict_get((Dict *)y->o, ((Str *)x->o)->p, ((Str *)x->o)->len) != NULL;
    case T_STR: return x->t == T_STR ? in_text((Str *)x->o, (Str *)y->o) : -1;
    }
    return -1;
}

int v2_byte_in(int64_t c, const V *y) {
    char p = (char)c;
    V x = v2_str(v2_str_char(&p, 1));
    return v2_in_at(&x, y);
}

static int contains(V y, V x, int *out) {
    *out = v2_in_at(&x, &y);
    if (*out >= 0) return 0;
    switch (y.t) {
    case T_LIST: {
        List *l = (List *)y.o;
        for (size_t i = 0; i < l->len; i++) {
            int e;
            if (v2_eq(l->items[i], x, &e)) return 1;
            if (e) { *out = 1; return 0; }
        }
        *out = 0;
        return 0;
    }
    case T_STR:
        if (V2_HANDLE(x)) return v2_handle_fail(x, "h in text", "text.includes(h)", "text:find(h, 1, true) ~= nil", "'in' on a str needs a str, got %s", v2_type_name(x));
        return v2_fail("TypeError", "'in' on a str needs a str, got %s", v2_type_name(x));
    case T_BYTES: {
        Bytes *b = (Bytes *)y.o;
        if (x.t == T_BYTES) {
            Bytes *sub = (Bytes *)x.o;
            *out = sub->len == 0 || (sub->len <= b->len && memmem(b->p, b->len, sub->p, sub->len) != NULL);
            return 0;
        }
        if (x.t == T_INT) {
            *out = x.i >= 0 && x.i <= 255 && b->len && memchr(b->p, (int)x.i, b->len) != NULL;
            return 0;
        }
        if (V2_HANDLE(x)) return v2_handle_fail(x, "h in data", "data.includes(h)", "data:find(h, 1, true) ~= nil", "'in' on bytes needs bytes or an int, got %s", v2_type_name(x));
        return v2_fail("TypeError", "'in' on bytes needs bytes or an int, got %s", v2_type_name(x));
    }
    }
    if (V2_HANDLE(y)) return v2_handle_fail(y, "x in h", "h.includes(x)", "h[x] ~= nil", "'in' needs a list, dict, str or bytes on the right, got handle");
    return v2_fail("TypeError", "'in' needs a list, dict, str or bytes on the right, got %s", v2_type_name(y));
}
