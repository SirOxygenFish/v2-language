/* Methods of str, bytes, list and dict (INTERNALS 5.11). Each borrows its receiver and its
 * bound arguments; v2m_<type>_<name> is found by the compiler by its name. */
#include "v2rt.h"

#include <math.h>
#include <stdio.h>
#include <stdlib.h>

int v2_call_one(V f, V *x, int site, V *out);
int v2_key_error(Str *key, Dict *d);

static int str_arg(V v, const char *f, const char *param, Str **out) {
    if (V2_HANDLE(v)) return v2_str_handle_fail(f, param);
    if (v.t != T_STR) return v2_fail("TypeError", "%s() argument '%s' must be a str, got %s", f, param, v2_type_name(v));
    *out = (Str *)v.o;
    return 0;
}

static int int_arg(V v, const char *f, const char *param, int64_t *out) {
    if (v.t != T_INT) return v2_fail("TypeError", "%s() argument '%s' must be an int, got %s", f, param, v2_type_name(v));
    *out = v.i;
    return 0;
}

static int normalize(int64_t i, size_t len, size_t *n) {
    int64_t k = i;
    if (i < 0 && __builtin_add_overflow(i, (int64_t)len, &k)) return 0;
    if (k < 0 || (uint64_t)k >= len) return 0;
    *n = (size_t)k;
    return 1;
}

/* Unicode White_Space at p (n bytes left): its length, or 0. */
static size_t space_at(const char *p, size_t n) {
    unsigned char c = (unsigned char)p[0];
    if (c == ' ' || (c >= 9 && c <= 13)) return 1;
    if (n >= 2 && c == 0xC2 && ((unsigned char)p[1] == 0x85 || (unsigned char)p[1] == 0xA0)) return 2;
    if (n >= 3 && c == 0xE1 && (unsigned char)p[1] == 0x9A && (unsigned char)p[2] == 0x80) return 3;
    if (n >= 3 && c == 0xE2 && (unsigned char)p[1] == 0x80) {
        unsigned char d = (unsigned char)p[2];
        if ((d >= 0x80 && d <= 0x8A) || d == 0xA8 || d == 0xA9 || d == 0xAF) return 3;
    }
    if (n >= 3 && c == 0xE2 && (unsigned char)p[1] == 0x81 && (unsigned char)p[2] == 0x9F) return 3;
    if (n >= 3 && c == 0xE3 && (unsigned char)p[1] == 0x80 && (unsigned char)p[2] == 0x80) return 3;
    return 0;
}

/* The length of a White_Space character ending at p + n, or 0. */
static size_t space_before(const char *p, size_t n) {
    for (size_t k = 1; k <= 3 && k <= n; k++) {
        size_t s = space_at(p + n - k, k);
        if (s == k) return k;
    }
    return 0;
}

static V substr(const char *p, size_t n) { return v2_str(n == 1 ? v2_str_char(p, 1) : v2_str_new(p, n)); }

/* Where `what` (not empty) is in s from byte `from` on, or NULL. */
static const char *next_hit(Str *s, size_t from, Str *what) {
    size_t left = s->len - from;
    if (what->len == 1) {
        /* Near ones without a call: fields are short. */
        const char *p = s->p + from;
        size_t near = left < 12 ? left : 12;
        for (size_t i = 0; i < near; i++)
            if (p[i] == what->p[0]) return p + i;
        return left > near ? memchr(p + near, what->p[0], left - near) : NULL;
    }
    return left >= what->len ? memmem(s->p + from, left, what->p, what->len) : NULL;
}

int v2_not_built_m(V *self, V *a, int site, V *out) {
    (void)self;
    (void)a;
    (void)site;
    (void)out;
    return v2_fail("Error", "this method isn't in built programs yet (v2 build, ROADMAP Phase 8)");
}

/* -- str ----------------------------------------------------------------------------------------- */

void v2_case(const char *s, size_t n, int upper, Buf *out);

static int case_map(V *self, V *out, int upper) {
    Str *s = (Str *)self->o;
    if (v2_str_chars(s) == (int64_t)s->len) {
        Str *to = v2_str_alloc(s->len);
        char first = upper ? 'a' : 'A';
        for (size_t i = 0; i < s->len; i++) {
            unsigned char c = (unsigned char)s->p[i];
            to->p[i] = (char)(c ^ ((unsigned char)(c - first) < 26) << 5);
        }
        to->chars = s->chars;
        v2_put(out, v2_str(to));
        return 0;
    }
    Buf b = {0};
    v2_case(s->p, s->len, upper, &b);
    v2_put(out, v2_str(v2_buf_take(&b)));
    return 0;
}

int v2m_str_upper(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    return case_map(self, out, 1);
}

int v2m_str_lower(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    return case_map(self, out, 0);
}

int v2m_str_trim(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Str *s = (Str *)self->o;
    size_t x = 0, y = s->len, k;
    while (x < y && (k = space_at(s->p + x, y - x))) x += k;
    while (y > x && (k = space_before(s->p + x, y - x))) y -= k;
    v2_put(out, substr(s->p + x, y - x));
    return 0;
}

int v2m_str_split(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o;
    List *l = v2_list_new(0);
    if (a[0].t == T_NULL) {
        size_t i = 0, k;
        while (i < s->len) {
            while (i < s->len && (k = space_at(s->p + i, s->len - i))) i += k;
            if (i >= s->len) break;
            size_t start = i;
            while (i < s->len && !space_at(s->p + i, s->len - i)) i++;
            v2_list_push(l, substr(s->p + start, i - start));
        }
        v2_put(out, v2_obj(T_LIST, l));
        return 0;
    }
    Str *sep;
    if (str_arg(a[0], "str.split", "sep", &sep)) {
        v2_decref_obj(&l->h);
        return 1;
    }
    if (!sep->len) {
        v2_decref_obj(&l->h);
        return v2_fail("ValueError", "str.split() separator must not be empty");
    }
    size_t start = 0;
    for (;;) {
        const char *hit = next_hit(s, start, sep);
        if (!hit) break;
        v2_list_push(l, substr(s->p + start, (size_t)(hit - (s->p + start))));
        start = (size_t)(hit - s->p) + sep->len;
    }
    v2_list_push(l, substr(s->p + start, s->len - start));
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2m_str_lines(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Str *s = (Str *)self->o;
    List *l = v2_list_new(0);
    size_t start = 0, i = 0;
    while (i < s->len) {
        if (s->p[i] == '\n' || s->p[i] == '\r') {
            v2_list_push(l, substr(s->p + start, i - start));
            i += s->p[i] == '\r' && i + 1 < s->len && s->p[i + 1] == '\n' ? 2 : 1;
            start = i;
        } else {
            i++;
        }
    }
    if (start < s->len) v2_list_push(l, substr(s->p + start, s->len - start));
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2m_str_replace(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *old, *new;
    if (str_arg(a[0], "str.replace", "old", &old) || str_arg(a[1], "str.replace", "new", &new)) return 1;
    if (!old->len) return v2_fail("ValueError", "str.replace() argument 'old' must not be empty");
    size_t start = 0;
    const char *hit;
    if (old->len == new->len) {
        Str *to = v2_str_new(s->p, s->len);
        if (old->len == 1) {
            const uint64_t ones = 0x0101010101010101, low = ones * 0x7f;
            uint64_t from = ones * (unsigned char)old->p[0], turn = ones * (unsigned char)(old->p[0] ^ new->p[0]);
            size_t i = 0;
            for (; i + 8 <= to->len; i += 8) {
                uint64_t x, d;
                memcpy(&x, to->p + i, 8);
                d = x ^ from;                             /* 0 in each byte that is the old one */
                d = ~(((d & low) + low) | d | low) >> 7;  /* 1 there, 0 in the others */
                x ^= (d << 8) - d & turn;                 /* 255 there */
                memcpy(to->p + i, &x, 8);
            }
            for (; i < to->len; i++)
                if (to->p[i] == old->p[0]) to->p[i] = new->p[0];
            v2_put(out, v2_str(to));
            return 0;
        }
        for (; (hit = next_hit(s, start, old)); start = (size_t)(hit - s->p) + old->len) memcpy(to->p + (hit - s->p), new->p, new->len);
        v2_put(out, v2_str(to));
        return 0;
    }
    Buf b = {0};
    while ((hit = next_hit(s, start, old))) {
        v2_buf_add(&b, s->p + start, (size_t)(hit - (s->p + start)));
        v2_buf_add(&b, new->p, new->len);
        start = (size_t)(hit - s->p) + old->len;
    }
    v2_buf_add(&b, s->p + start, s->len - start);
    v2_put(out, v2_str(v2_buf_take(&b)));
    return 0;
}

int v2m_str_starts_with(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *p;
    if (str_arg(a[0], "str.starts_with", "p", &p)) return 1;
    v2_put(out, v2_bool(p->len <= s->len && v2_same(s->p, p->p, p->len)));
    return 0;
}

int v2m_str_ends_with(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *p;
    if (str_arg(a[0], "str.ends_with", "p", &p)) return 1;
    v2_put(out, v2_bool(p->len <= s->len && v2_same(s->p + s->len - p->len, p->p, p->len)));
    return 0;
}

int v2m_str_index_of(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *sub;
    if (str_arg(a[0], "str.index_of", "sub", &sub)) return 1;
    const char *hit = sub->len == 0 ? s->p : sub->len <= s->len ? memmem(s->p, s->len, sub->p, sub->len) : NULL;
    if (!hit) {
        v2_put(out, v2_int(-1));
        return 0;
    }
    int64_t c = 0;
    for (const char *q = s->p; q < hit; q++) c += ((unsigned char)*q & 0xC0) != 0x80;
    v2_put(out, v2_int(c));
    return 0;
}

int v2m_str_encode(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Str *s = (Str *)self->o;
    v2_put(out, v2_obj(T_BYTES, v2_bytes_new((const uint8_t *)s->p, s->len)));
    return 0;
}

/* -- bytes --------------------------------------------------------------------------------------- */

/* Where valid UTF-8 ends in p, or n when all of it is. */
static size_t valid_up_to(const uint8_t *p, size_t n) {
    size_t i = 0;
    while (i < n) {
        uint8_t c = p[i];
        size_t len = c < 0x80 ? 1 : (c & 0xE0) == 0xC0 ? 2 : (c & 0xF0) == 0xE0 ? 3 : (c & 0xF8) == 0xF0 ? 4 : 0;
        if (!len || i + len > n) return i;
        for (size_t k = 1; k < len; k++)
            if ((p[i + k] & 0xC0) != 0x80) return i;
        if (len == 2 && c < 0xC2) return i;
        if (len == 3 && ((c == 0xE0 && p[i + 1] < 0xA0) || (c == 0xED && p[i + 1] >= 0xA0))) return i;
        if (len == 4 && ((c == 0xF0 && p[i + 1] < 0x90) || (c == 0xF4 && p[i + 1] >= 0x90) || c > 0xF4)) return i;
        i += len;
    }
    return n;
}

int v2m_bytes_decode(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Bytes *b = (Bytes *)self->o;
    size_t ok = valid_up_to(b->p, b->len);
    if (ok < b->len)
        return v2_fail_hint("ValueError", "V2's decode() reads UTF-8 only: for another encoding, decode in a block, as in @py(b) { b.decode(\"cp1254\") }",
                            "invalid UTF-8 at byte offset %zu", ok);
    v2_put(out, substr((const char *)b->p, b->len));
    return 0;
}

int v2m_bytes_hex(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Bytes *b = (Bytes *)self->o;
    Str *s = v2_str_alloc(b->len * 2);
    static const char hexd[] = "0123456789abcdef";
    for (size_t i = 0; i < b->len; i++) {
        s->p[2 * i] = hexd[b->p[i] >> 4];
        s->p[2 * i + 1] = hexd[b->p[i] & 15];
    }
    v2_put(out, v2_str(s));
    return 0;
}

/* -- list ---------------------------------------------------------------------------------------- */

static List *copy_items(List *l) {
    List *c = v2_list_new(l->len);
    for (size_t i = 0; i < l->len; i++) {
        v2_inc(l->items[i]);
        c->items[c->len++] = l->items[i];
    }
    return c;
}

int v2m_list_push(V *self, V *a, int site, V *out) {
    (void)site;
    List *items = copy_items((List *)a[0].o);
    List *l = (List *)self->o;
    for (size_t i = 0; i < items->len; i++) {
        v2_list_push(l, items->items[i]);
        items->items[i] = V2_NULLV;
    }
    v2_decref_obj(&items->h);
    v2_put(out, V2_NULLV);
    return 0;
}

int v2m_list_pop(V *self, V *a, int site, V *out) {
    (void)site;
    int64_t i;
    if (int_arg(a[0], "list.pop", "i", &i)) return 1;
    List *l = (List *)self->o;
    if (!l->len) return v2_fail("IndexError", "pop from empty list");
    size_t k;
    if (!normalize(i, l->len, &k)) return v2_fail("IndexError", "list index %lld out of range (length %zu)", (long long)i, l->len);
    v2_put(out, l->items[k]);
    memmove(l->items + k, l->items + k + 1, (l->len - k - 1) * sizeof(V));
    l->len--;
    return 0;
}

int v2m_list_get(V *self, V *a, int site, V *out) {
    (void)site;
    int64_t i;
    if (int_arg(a[0], "list.get", "i", &i)) return 1;
    List *l = (List *)self->o;
    size_t k;
    v2_put(out, normalize(i, l->len, &k) ? l->items[k] : a[1]);
    v2_inc(*out);
    return 0;
}

int v2m_list_insert(V *self, V *a, int site, V *out) {
    (void)site;
    int64_t i;
    if (int_arg(a[0], "list.insert", "i", &i)) return 1;
    List *l = (List *)self->o;
    int64_t len = (int64_t)l->len, k = i;
    if (i < 0 && __builtin_add_overflow(i, len, &k)) k = INT64_MIN;
    if (k < 0) k = 0;
    if (k > len) k = len;
    v2_inc(a[1]);
    v2_list_push(l, a[1]);
    memmove(l->items + k + 1, l->items + k, (size_t)(len - k) * sizeof(V));
    l->items[k] = a[1];
    l->items[k].konst = 0;
    v2_put(out, V2_NULLV);
    return 0;
}

int v2m_list_reverse(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    List *l = (List *)self->o;
    for (size_t i = 0, j = l->len; i + 1 < j; i++, j--) {
        V t = l->items[i];
        l->items[i] = l->items[j - 1];
        l->items[j - 1] = t;
    }
    v2_put(out, V2_NULLV);
    return 0;
}

int v2m_list_map(V *self, V *a, int site, V *out) {
    List *items = copy_items((List *)self->o);
    List *r = v2_list_new(items->len);
    for (size_t i = 0; i < items->len; i++) {
        V x = items->items[i], y;
        items->items[i] = V2_NULLV;
        if (v2_call_one(a[0], &x, site, &y)) {
            v2_decref_obj(&items->h);
            v2_decref_obj(&r->h);
            return 1;
        }
        v2_put(&r->items[r->len++], y);
    }
    v2_decref_obj(&items->h);
    v2_put(out, v2_obj(T_LIST, r));
    return 0;
}

int v2m_list_filter(V *self, V *a, int site, V *out) {
    List *items = copy_items((List *)self->o);
    List *r = v2_list_new(0);
    for (size_t i = 0; i < items->len; i++) {
        V x = items->items[i], y;
        v2_inc(x);
        if (v2_call_one(a[0], &x, site, &y)) {
            v2_decref_obj(&items->h);
            v2_decref_obj(&r->h);
            return 1;
        }
        if (v2_truth(&y)) {
            v2_list_add(r, items->items[i]);
            items->items[i] = V2_NULLV;
        }
    }
    v2_decref_obj(&items->h);
    v2_put(out, v2_obj(T_LIST, r));
    return 0;
}

int v2m_list_join(V *self, V *a, int site, V *out) {
    Str *sep;
    if (str_arg(a[0], "list.join", "sep", &sep)) return 1;
    List *l = (List *)self->o;
    size_t texts = 0, len = 0;
    while (texts < l->len && l->items[texts].t == T_STR) len += ((Str *)l->items[texts++].o)->len;
    if (texts && texts == l->len) {
        Str *to = v2_str_alloc(len + (texts - 1) * sep->len);
        char *p = to->p;
        for (size_t i = 0; i < texts; i++) {
            Str *x = (Str *)l->items[i].o;
            if (i) p = mempcpy(p, sep->p, sep->len);
            p = mempcpy(p, x->p, x->len);
        }
        v2_put(out, v2_str(to));
        return 0;
    }
    List *items = copy_items((List *)self->o);
    Buf b = {0};
    for (size_t i = 0; i < items->len; i++) {
        if (i) v2_buf_add(&b, sep->p, sep->len);
        V x = items->items[i];
        if (x.t == T_STR) v2_buf_add(&b, ((Str *)x.o)->p, ((Str *)x.o)->len);
        else if (v2_repr(&b, x, 0, site)) {
            free(b.p);
            v2_decref_obj(&items->h);
            return 1;
        }
    }
    v2_decref_obj(&items->h);
    v2_put(out, v2_str(v2_buf_take(&b)));
    return 0;
}

int v2m_list_index_of(V *self, V *a, int site, V *out) {
    (void)site;
    List *l = (List *)self->o;
    for (size_t i = 0; i < l->len; i++) {
        int e;
        if (v2_eq(l->items[i], a[0], &e)) return 1;
        if (e) {
            v2_put(out, v2_int((int64_t)i));
            return 0;
        }
    }
    v2_put(out, v2_int(-1));
    return 0;
}

int v2m_list_copy(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    v2_put(out, v2_obj(T_LIST, copy_items((List *)self->o)));
    return 0;
}

/* sort: 5.2's order over numbers (NaN last) or strings, stable */
static int key_cmp(V a, V b) {
    int an = a.t == T_FLOAT && isnan(a.f), bn = b.t == T_FLOAT && isnan(b.f);
    if (an || bn) return an == bn ? 0 : an ? 1 : -1;
    int c;
    if (v2_order(a, b, "<", &c)) {
        v2_decref_obj(&v2_err->h);
        v2_err = NULL;
        return 0;
    }
    return c == 2 ? 0 : c;
}

/* An item to sort: its place, and its key as a number in the same order. Where two numbers are the
 * same the keys may still differ (`exact` 0): a string's is its first eight bytes, an int's next to
 * floats the float nearest to it. */
typedef struct Ranked {
    uint64_t rank;
    size_t at;
} Ranked;

typedef struct Order {
    const V *keys;
    int exact, reverse;
} Order;

static uint64_t float_rank(double x) {
    if (isnan(x)) return UINT64_MAX; /* last */
    uint64_t b;
    x += 0.0; /* -0.0 is 0.0 */
    memcpy(&b, &x, 8);
    return b >> 63 ? ~b : b | 1ull << 63;
}

static uint64_t text_rank(Str *s) {
    unsigned char first[8] = {0};
    memcpy(first, s->p, s->len < 8 ? s->len : 8);
    uint64_t r = 0;
    for (int i = 0; i < 8; i++) r = r << 8 | first[i];
    return r;
}

static inline int goes_before(const Order *o, Ranked a, Ranked b) {
    if (a.rank != b.rank) return a.rank < b.rank;
    if (o->exact) return 0;
    int c = key_cmp(o->keys[a.at], o->keys[b.at]);
    return o->reverse ? c > 0 : c < 0;
}

static void merge_sort(const Order *o, Ranked *x, Ranked *tmp, size_t n) {
    if (n <= 8) {
        for (size_t i = 1; i < n; i++) {
            Ranked k = x[i];
            size_t j = i;
            for (; j && goes_before(o, k, x[j - 1]); j--) x[j] = x[j - 1];
            x[j] = k;
        }
        return;
    }
    size_t m = n / 2;
    merge_sort(o, x, tmp, m);
    merge_sort(o, x + m, tmp, n - m);
    if (!goes_before(o, x[m], x[m - 1])) return;
    memcpy(tmp, x, m * sizeof *x);
    size_t i = 0, j = m, k = 0;
    while (i < m && j < n) {
        int later = goes_before(o, x[j], tmp[i]);
        x[k++] = later ? x[j] : tmp[i];
        j += (size_t)later;
        i += (size_t)!later;
    }
    memcpy(x + k, tmp + i, (m - i) * sizeof *x);
}

int v2m_list_sort(V *self, V *a, int site, V *out) {
    int reverse;
    if (a[1].t != T_BOOL) return v2_fail("TypeError", "list.sort() argument 'reverse' must be a bool, got %s", v2_type_name(a[1]));
    reverse = (int)a[1].i;
    List *l = (List *)self->o;
    List *items = copy_items(l);
    List *keys;
    if (a[0].t == T_NULL) {
        keys = copy_items(items);
    } else {
        keys = v2_list_new(items->len);
        for (size_t i = 0; i < items->len; i++) {
            V x = items->items[i], y;
            v2_inc(x);
            if (v2_call_one(a[0], &x, site, &y)) {
                v2_decref_obj(&items->h);
                v2_decref_obj(&keys->h);
                return 1;
            }
            keys->items[keys->len++] = y;
        }
        if (l->len != items->len) {
            v2_decref_obj(&items->h);
            v2_decref_obj(&keys->h);
            return v2_fail("ValueError", "list modified during sort()");
        }
    }
    int r = 0;
    int kind0 = -1;
    for (size_t i = 0; i < keys->len && !r; i++) {
        V k = keys->items[i];
        int kind = k.t == T_INT || k.t == T_FLOAT ? 0 : k.t == T_STR ? 1 : -1;
        if (kind < 0 && V2_HANDLE(k)) r = v2_handle_fail(k, "sorted(h)", "[...h].sort()", "table.sort(h)", "cannot sort a list containing handle (only numbers or strings)");
        else if (kind < 0) r = v2_fail("TypeError", "cannot sort a list containing %s (only numbers or strings)", v2_type_name(k));
    }
    if (!r && keys->len) {
        V k0 = keys->items[0];
        kind0 = k0.t == T_STR;
        for (size_t i = 0; i < keys->len && !r; i++) {
            int kind = keys->items[i].t == T_STR;
            if (kind != kind0) r = v2_fail("TypeError", "cannot sort a list mixing %s and %s", v2_type_name(k0), v2_type_name(keys->items[i]));
        }
    }
    if (!r) {
        size_t n = items->len;
        Ranked *ix = v2_alloc((n + 1) * sizeof *ix), *tmp = v2_alloc((n / 2 + 1) * sizeof *tmp);
        size_t ints = 0, floats = 0;
        for (size_t i = 0; i < n; i++) {
            ints += keys->items[i].t == T_INT;
            floats += keys->items[i].t == T_FLOAT;
        }
        for (size_t i = 0; i < n; i++) {
            V k = keys->items[i];
            uint64_t rank = ints == n ? (uint64_t)k.i ^ 1ull << 63 : k.t == T_STR ? text_rank((Str *)k.o) : float_rank(k.t == T_INT ? (double)k.i : k.f);
            ix[i] = (Ranked){reverse ? ~rank : rank, i};
        }
        merge_sort(&(Order){keys->items, ints == n || floats == n, reverse}, ix, tmp, n);
        V *sorted = v2_arr(n * sizeof(V));
        for (size_t i = 0; i < n; i++) {
            sorted[i] = items->items[ix[i].at];
            v2_inc(sorted[i]);
        }
        for (size_t i = 0; i < l->len; i++) v2_dec(l->items[i]);
        v2_arr_free(l->items, l->cap * sizeof(V));
        l->items = sorted;
        l->len = l->cap = n;
        free(ix);
        free(tmp);
    }
    v2_decref_obj(&items->h);
    v2_decref_obj(&keys->h);
    if (r) return 1;
    v2_put(out, V2_NULLV);
    return 0;
}

/* -- dict ---------------------------------------------------------------------------------------- */

int v2m_dict_keys(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Dict *d = (Dict *)self->o;
    List *l = v2_list_new(d->n);
    for (size_t i = 0; i < d->used; i++)
        if (d->e[i].k) {
            d->e[i].k->h.rc++;
            l->items[l->len++] = v2_str(d->e[i].k);
        }
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2m_dict_values(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Dict *d = (Dict *)self->o;
    List *l = v2_list_new(d->n);
    for (size_t i = 0; i < d->used; i++)
        if (d->e[i].k) {
            v2_inc(d->e[i].v);
            l->items[l->len++] = d->e[i].v;
        }
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2m_dict_get(V *self, V *a, int site, V *out) {
    (void)site;
    Str *k;
    if (str_arg(a[0], "dict.get", "k", &k)) return 1;
    V *v = v2_dict_get((Dict *)self->o, k->p, k->len);
    v2_put(out, v ? *v : a[1]);
    v2_inc(*out);
    return 0;
}

int v2m_dict_remove(V *self, V *a, int site, V *out) {
    (void)site;
    Str *k;
    if (str_arg(a[0], "dict.remove", "k", &k)) return 1;
    Dict *d = (Dict *)self->o;
    if (v2_dict_remove(d, k->p, k->len, out)) return 0;
    return v2_key_error(k, d);
}

int v2m_dict_copy(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Dict *d = (Dict *)self->o, *c = v2_dict_sized(d->n);
    for (size_t i = 0; i < d->used; i++)
        if (d->e[i].k) {
            d->e[i].k->h.rc++;
            v2_inc(d->e[i].v);
            v2_dict_add(c, d->e[i].k, d->e[i].v);
        }
    v2_put(out, v2_obj(T_DICT, c));
    return 0;
}
