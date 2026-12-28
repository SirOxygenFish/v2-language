/* Methods of str, bytes, list and dict (INTERNALS 5.11). Each borrows its receiver and its
 * bound arguments; v2m_<type>_<name> is found by the compiler by its name. */
#include "v2rt.h"

#include <math.h>
#include <stdio.h>
#include <stdlib.h>

int v2_call_one(V f, const V *x, int site, V *out);
int v2_key_error(Str *key, Dict *d);

static __attribute__((noinline)) size_t far_space(const char *p, size_t n) {
    unsigned char c = (unsigned char)p[0];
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

/* Unicode White_Space at p (n bytes left): its length, or 0. */
static inline size_t space_at(const char *p, size_t n) {
    unsigned char c = (unsigned char)p[0];
    if (c < 0x80) return c == ' ' || (c >= 9 && c <= 13);
    return c == 0xC2 || (c >= 0xE1 && c <= 0xE3) ? far_space(p, n) : 0;
}

/* The length of a White_Space character ending at p + n, or 0. */
static size_t space_before(const char *p, size_t n) {
    for (size_t k = 1; k <= 3 && k <= n; k++) {
        size_t s = space_at(p + n - k, k);
        if (s == k) return k;
    }
    return 0;
}

/* The text without the White_Space around it. */
void v2_trim(const char **p, size_t *n) {
#define MAYBE(c) ((unsigned char)((c) - 33) > 93) /* not a visible ASCII character */
    for (size_t k; *n && MAYBE((*p)[0]) && (k = space_at(*p, *n)); *p += k) *n -= k;
    for (size_t k; *n && MAYBE((*p)[*n - 1]) && (k = space_before(*p, *n));) *n -= k;
#undef MAYBE
}

static inline Str *part(const char *p, size_t n) { return n == 1 ? v2_str_char(p, 1) : v2_str_new(p, n); }

static V substr(const char *p, size_t n) { return v2_str(part(p, n)); }

/* The same as the last item of l, which is being made. */
static inline void add_part(List *l, const char *p, size_t n) {
    Str *s = part(p, n);
    V *to = v2_room(l);
    V2_LIT(*to, T_STR, s);
}

#define ONES 0x0101010101010101u

/* Eight times the place (0 to 7) of the first byte of w that is the one `one` holds eight times, and some; 0 when none is. */
static inline uint64_t first_in(uint64_t w, uint64_t one) {
    uint64_t d = w ^ one;
    d = (d - ONES) & ~d & V2_HIGH;
    return d ? (uint64_t)__builtin_ctzll(d) : 0;
}

/* Where `what` (not empty) is in s from byte `from` on, or NULL. */
static const char *next_hit(Str *s, size_t from, Str *what) {
    size_t left = s->len - from;
    const char *p = s->p + from;
    if (what->len > 1) return left >= what->len ? memmem(p, left, what->p, what->len) : NULL;
    /* Near ones without a call, as fields are short; the last bytes of s with those before them. */
    uint64_t one = ONES * (unsigned char)what->p[0], d;
    for (int k = 0; k < 2 && left >= 8; k++, p += 8, left -= 8)
        if ((d = first_in(v2_word(p), one))) return p + d / 8;
    if (left >= 8) return memchr(p, what->p[0], left);
    if (s->len < 8) {
        for (; left; p++, left--)
            if (*p == what->p[0]) return p;
        return NULL;
    }
    d = left ? first_in(v2_word(p + left - 8) >> (64 - 8 * left), one) : 0;
    return d && d / 8 < left ? p + d / 8 : NULL;
}

/* The byte of s, from i on, where the next White_Space is, or the next line break; its end where there is none. Eight bytes at
 * a time: of them only those that aren't visible ASCII, or are below 14, are looked at (and now and then one more). */
static size_t next_space(const Str *s, size_t i) {
    for (; i + 8 <= s->len; i += 8) {
        uint64_t w = v2_word(s->p + i);
        for (uint64_t d = ((w - ONES * 33) | w) & V2_HIGH; d; d &= d - 1) {
            size_t at = i + (size_t)__builtin_ctzll(d) / 8;
            if (space_at(s->p + at, s->len - at)) return at;
        }
    }
    while (i < s->len && !space_at(s->p + i, s->len - i)) i++;
    return i;
}

static size_t next_break(const Str *s, size_t i) {
    for (; i + 8 <= s->len; i += 8) {
        uint64_t w = v2_word(s->p + i);
        for (uint64_t d = (w - ONES * 14) & ~w & V2_HIGH; d; d &= d - 1) {
            size_t at = i + (size_t)__builtin_ctzll(d) / 8;
            if (s->p[at] == '\n' || s->p[at] == '\r') return at;
        }
    }
    while (i < s->len && s->p[i] != '\n' && s->p[i] != '\r') i++;
    return i;
}

/* s, of which nothing changes. (One with room to grow is copied: the room goes with it.) */
static V itself(Str *s) {
    if (s->cap > s->len + 1) return v2_str(v2_str_new(s->p, s->len));
    s->h.rc++;
    return v2_str(s);
}

/* The n bytes at p, eight at most, in a word, some of them twice; and back. */
static inline uint64_t some(const char *p, size_t n) {
    if (n == 8) return v2_word(p);
    if (n >= 4) return v2_half(p) | v2_half(p + n - 4) << 32;
    return n ? (uint64_t)((unsigned char)p[0] | (unsigned char)p[n / 2] << 8 | (unsigned char)p[n - 1] << 16) : 0;
}

static inline void put_some(char *to, uint64_t w, size_t n) {
    if (n == 8) {
        memcpy(to, &w, 8);
    } else if (n >= 4) {
        uint32_t x = (uint32_t)w, y = (uint32_t)(w >> 32);
        memcpy(to, &x, 4);
        memcpy(to + n - 4, &y, 4);
    } else if (n) {
        to[0] = (char)w, to[n / 2] = (char)(w >> 8), to[n - 1] = (char)(w >> 16);
    }
}

/* s with `turn(word, a, b)` of its words from byte `from` on (nothing changes before it), the last of which has bytes of the
 * one before where they don't come out even. `turn` treats a byte the same wherever it is, and gives as many characters. */
static inline __attribute__((always_inline)) V by_words(Str *s, size_t from, uint64_t (*turn)(uint64_t, uint64_t, uint64_t), uint64_t a, uint64_t b) {
    const char *p = s->p;
    size_t n = s->len, step = n < 8 ? n : 8, last = n - step, i = from < last ? from : last;
    for (uint64_t w; w = some(p + i, step), turn(w, a, b) == w; i = i + 8 < last ? i + 8 : last)
        if (i == last) return itself(s);
    Str *to = v2_str_alloc(n);
    if (i) memcpy(to->p, p, i);
    for (; i < last; i += 8) {
        uint64_t x = turn(v2_word(p + i), a, b);
        memcpy(to->p + i, &x, 8);
    }
    put_some(to->p + last, turn(some(p + last, step), a, b), step);
    to->chars = s->chars;
    return v2_str(to);
}

/* Eight ASCII characters, the letters from `first` ('a' or 'A') on in the other case. */
static inline uint64_t other_case(uint64_t w, uint64_t first, uint64_t none) {
    (void)none;
    return w ^ (((w + ONES * (128 - first)) & ~(w + ONES * (102 - first)) & V2_HIGH) >> 2);
}

/* `from` and `turn` hold a byte eight times: where w has the first, the second is what makes it the new one. */
static inline uint64_t swapped(uint64_t w, uint64_t from, uint64_t turn) {
    uint64_t d = w ^ from;                                  /* 0 in each byte that is the old one */
    d = ~(((d & ~V2_HIGH) + ~V2_HIGH) | d | ~V2_HIGH) >> 7; /* 1 there, 0 in the others */
    return w ^ (((d << 8) - d) & turn);                     /* 255 there */
}

/* -- str ----------------------------------------------------------------------------------------- */

void v2_case(const char *s, size_t n, int upper, Buf *out);

static int case_map(V *self, V *out, int upper) {
    Str *s = (Str *)self->o;
    if (v2_chars(s) == (int64_t)s->len) {
        v2_put(out, by_words(s, 0, other_case, upper ? 'a' : 'A', 0));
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
    const char *p = s->p;
    size_t n = s->len;
    v2_trim(&p, &n);
    v2_put(out, n == s->len ? itself(s) : substr(p, n));
    return 0;
}

int v2m_str_split(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *sep = NULL;
    if (a[0].t != T_NULL) {
        if (v2_arg_str(a[0], "str.split", "sep", &sep)) return 1;
        if (!sep->len) return v2_fail("ValueError", "str.split() separator must not be empty");
    }
    List *l = v2_list_new(0);
    if (!sep) {
        size_t i = 0, k;
        while (i < s->len) {
            while (i < s->len && (k = space_at(s->p + i, s->len - i))) i += k;
            if (i >= s->len) break;
            size_t start = i;
            i = next_space(s, i);
            add_part(l, s->p + start, i - start);
        }
        v2_put(out, v2_obj(T_LIST, l));
        return 0;
    }
    size_t start = 0;
    for (;;) {
        const char *hit = next_hit(s, start, sep);
        if (!hit) break;
        add_part(l, s->p + start, (size_t)(hit - (s->p + start)));
        start = (size_t)(hit - s->p) + sep->len;
    }
    add_part(l, s->p + start, s->len - start);
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

/* The next line of s, which has one more: it->i is where it begins, it->n its index. */
Str *v2_next_line(const Str *s, Iter *it) {
    size_t i = it->i, end = next_break(s, i);
    it->i = end + (end + 1 < s->len && s->p[end] == '\r' && s->p[end + 1] == '\n' ? 2 : 1);
    it->n++;
    return part(s->p + i, end - i);
}

int v2m_str_lines(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Str *s = (Str *)self->o;
    List *l = v2_list_new(0);
    for (Iter it = {0}; it.i < s->len;) {
        Str *line = v2_next_line(s, &it);
        V *to = v2_room(l);
        V2_LIT(*to, T_STR, line);
    }
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2m_str_replace(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *old, *new;
    if (v2_arg_str(a[0], "str.replace", "old", &old) || v2_arg_str(a[1], "str.replace", "new", &new)) return 1;
    if (!old->len) return v2_fail("ValueError", "str.replace() argument 'old' must not be empty");
    if (old->len == 1 && new->len == 1) {
        /* (In a long text `memchr` is the quicker one to find where to begin.) */
        const char *first = s->len > 64 ? memchr(s->p, old->p[0], s->len) : s->p;
        uint64_t from = ONES * (unsigned char)old->p[0], turn = ONES * (unsigned char)(old->p[0] ^ new->p[0]);
        v2_put(out, first ? by_words(s, (size_t)(first - s->p), swapped, from, turn) : itself(s));
        return 0;
    }
    size_t start = 0;
    const char *hit = next_hit(s, 0, old);
    if (!hit) {
        v2_put(out, itself(s));
        return 0;
    }
    if (old->len == new->len) {
        Str *to = v2_str_new(s->p, s->len);
        for (; hit; hit = next_hit(s, start, old)) {
            start = (size_t)(hit - s->p) + old->len;
            v2_bytes(to->p + (hit - s->p), new->p, new->len);
        }
        if (v2_chars(new) != v2_chars(old)) to->chars = -1;
        v2_put(out, v2_str(to));
        return 0;
    }
    Buf b = {0};
    v2_buf_room(&b, s->len + new->len);
    for (; hit; hit = next_hit(s, start, old)) {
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
    if (v2_arg_str(a[0], "str.starts_with", "p", &p)) return 1;
    v2_put(out, v2_bool(p->len <= s->len && v2_same(s->p, p->p, p->len)));
    return 0;
}

int v2m_str_ends_with(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *p;
    if (v2_arg_str(a[0], "str.ends_with", "p", &p)) return 1;
    v2_put(out, v2_bool(p->len <= s->len && v2_same(s->p + s->len - p->len, p->p, p->len)));
    return 0;
}

int v2m_str_index_of(V *self, V *a, int site, V *out) {
    (void)site;
    Str *s = (Str *)self->o, *sub;
    if (v2_arg_str(a[0], "str.index_of", "sub", &sub)) return 1;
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

int v2m_bytes_decode(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    Bytes *b = (Bytes *)self->o;
    int cut;
    size_t ok = v2_utf8_valid(b->p, b->len, &cut);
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

/* The items from `from` on moved to `to` on. */
static void shift(List *l, size_t from, size_t to) {
    size_t n = l->len - from, width = v2_width(l->h.form);
    if (!l->h.form) memmove(l->items + to, l->items + from, n * sizeof(V));
    else memmove((char *)V2_NUMS(l) + to * width, (char *)V2_NUMS(l) + from * width, n * width);
}

/* The method table's entry, by which v2_call_method knows push and does it itself. */
int v2m_list_push(V *self, V *a, int site, V *out) {
    (void)self, (void)a, (void)site, (void)out;
    abort();
}

int v2m_list_pop(V *self, V *a, int site, V *out) {
    (void)site;
    int64_t i;
    if (v2_arg_int(a[0], "list.pop", "i", &i)) return 1;
    List *l = (List *)self->o;
    if (!l->len) return v2_fail("IndexError", "pop from empty list");
    size_t k;
    if (!v2_place(i, l->len, &k)) return v2_fail("IndexError", "list index %lld out of range (length %zu)", (long long)i, l->len);
    v2_put(out, v2_it(l, k));
    shift(l, k + 1, k);
    l->len--;
    return 0;
}

int v2m_list_get(V *self, V *a, int site, V *out) {
    (void)site;
    int64_t i;
    if (v2_arg_int(a[0], "list.get", "i", &i)) return 1;
    List *l = (List *)self->o;
    size_t k;
    v2_put(out, v2_place(i, l->len, &k) ? v2_it(l, k) : a[1]);
    v2_inc(*out);
    return 0;
}

int v2m_list_insert(V *self, V *a, int site, V *out) {
    (void)site;
    int64_t i;
    if (v2_arg_int(a[0], "list.insert", "i", &i)) return 1;
    List *l = (List *)self->o;
    int64_t len = (int64_t)l->len, k = i;
    if (i < 0 && __builtin_add_overflow(i, len, &k)) k = INT64_MIN;
    if (k < 0) k = 0;
    if (k > len) k = len;
    if (l->len == l->cap) v2_list_grow(l);
    shift(l, (size_t)k, (size_t)k + 1);
    l->len++;
    v2_inc(a[1]);
    v2_stored(&l->h, a[1].t);
    a[1].konst = 0;
    v2_put_it(l, (size_t)k, a[1]);
    v2_put(out, V2_NULLV);
    return 0;
}

/* The n things of `width` bytes at p in the opposite order. */
static inline __attribute__((always_inline)) void turn(char *p, size_t n, size_t width) {
    for (char *q = p + n * width; q > p + width; p += width) {
        char t[sizeof(V)];
        q -= width;
        memcpy(t, p, width);
        memcpy(p, q, width);
        memcpy(q, t, width);
    }
}

int v2m_list_reverse(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    List *l = (List *)self->o;
    if (!l->h.form) turn((char *)l->items, l->len, sizeof(V));
    else if (l->h.form == T_BOOL) turn(V2_NUMS(l), l->len, sizeof(_Bool));
    else turn(V2_NUMS(l), l->len, sizeof(double));
    v2_put(out, V2_NULLV);
    return 0;
}

/* The error of a method's call of f with an item: one that names the method and what it calls f with, where f can't be
 * called so (src/runtime/methods.rs `callback_error`). */
static __attribute__((cold, noinline)) int callback_failed(const char *method, V f) {
    int sort = !strcmp(method, "sort"), needs = 0, takes;
    if (V2_FOREIGN(f)) return 1;
    if (f.t != T_FUNC) {
        char hint[160];
        if (sort) strcpy(hint, "the key is a function that gives what to sort by, as in xs.sort(key: p => p.age); xs.sort(reverse: true) sorts descending");
        else snprintf(hint, sizeof hint, "give the function itself, as in xs.%s(f), not the result of a call", method);
        return v2_fail_hint("TypeError", hint, "list.%s() argument '%s' must be a func, got %s", method, sort ? "key" : "f", v2_type_name(f));
    }
    const V2Fn *fn = ((Func *)f.o)->fn;
    const Builtin *bi = ((Func *)f.o)->bi;
    if (fn) {
        takes = fn->np + (fn->rest_name != NULL);
        for (int i = 0; i < fn->np; i++) needs += !fn->hasdef[i];
    } else {
        takes = bi->np;
        for (int i = 0; i < bi->np; i++) needs += !bi->p[i].has_def && !bi->p[i].rest;
    }
    if (needs < 2 && takes) return 1;
    const char *hint = !takes ? NULL
                     : sort   ? "sort() takes no comparator: xs.sort() sorts numbers or text, xs.sort(key: p => p.age) by a field, and reverse: true sorts descending"
                              : "for the index too, write for i, x in xs { … }";
    char wants[32] = "takes none";
    if (takes) snprintf(wants, sizeof wants, "needs %d", needs);
    return v2_fail_hint("ArityError", hint, "list.%s() calls its %s with one argument, the item, but %s() %s", method, sort ? "key" : "function",
                        fn ? fn->name->p : bi->name->p, wants);
}

static inline __attribute__((always_inline)) int map(V *self, V *a, int site, V *out, int form) {
    List *l = (List *)self->o, *items = v2_list_part(l, 0, l->len);
    List *r = form ? v2_nums_new(form, items->len) : v2_list_new(items->len);
    for (size_t i = 0; i < items->len; i++) {
        V x = v2_it(items, i), y;
        if (v2_call_one(a[0], &x, site, &y)) {
            v2_decref_obj(&items->h);
            v2_decref_obj(&r->h);
            return callback_failed("map", a[0]);
        }
        if (form) v2_put_it(r, r->len++, y);
        else v2_put(&r->items[r->len++], y);
    }
    v2_decref_obj(&items->h);
    v2_put(out, v2_obj(T_LIST, r));
    return 0;
}

int v2m_list_map(V *self, V *a, int site, V *out) { return map(self, a, site, out, 0); }

int v2_map_nums(V *self, V *a, int site, V *out, int form) { return map(self, a, site, out, form); }

int v2m_list_filter(V *self, V *a, int site, V *out) {
    List *l = (List *)self->o, *items = v2_list_part(l, 0, l->len);
    List *r = v2_list_like(l, 0);
    for (size_t i = 0; i < items->len; i++) {
        V x = v2_it(items, i), y;
        if (v2_call_one(a[0], &x, site, &y)) {
            v2_decref_obj(&items->h);
            v2_decref_obj(&r->h);
            return callback_failed("filter", a[0]);
        }
        if (!v2_truth(&y)) continue;
        if (l->h.form) v2_list_more(r, x);
        else {
            v2_list_add(r, x);
            items->items[i] = V2_NULLV;
        }
    }
    v2_decref_obj(&items->h);
    v2_put(out, v2_obj(T_LIST, r));
    return 0;
}

int v2m_list_join(V *self, V *a, int site, V *out) {
    Str *sep;
    if (v2_arg_str(a[0], "list.join", "sep", &sep)) return 1;
    List *l = (List *)self->o;
    size_t texts = 0, len = 0, most = l->h.form ? 0 : l->len;
    while (texts < most && l->items[texts].t == T_STR) len += ((Str *)l->items[texts++].o)->len;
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
    List *items = v2_list_values((List *)self->o);
    Buf b = {0};
    for (size_t i = 0; i < items->len; i++) {
        if (i) v2_buf_add(&b, sep->p, sep->len);
        V x = items->items[i];
        if (x.t == T_STR) v2_buf_add(&b, ((Str *)x.o)->p, ((Str *)x.o)->len);
        else if (v2_repr(&b, x, site)) {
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
    size_t i = 0;
    int e = v2_find_in(l, a[0], &i);
    while (e < 0) { /* (Only an item that is a container can tell whether it is the same.) */
        if (v2_eq(l->items[i], a[0], &e)) return 1;
        if (!e && ++i < l->len) e = -1;
    }
    v2_put(out, v2_int(e ? (int64_t)i : -1));
    return 0;
}

int v2m_list_copy(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    List *l = (List *)self->o;
    v2_put(out, v2_obj(T_LIST, v2_list_part(l, 0, l->len)));
    return 0;
}

/* sort: 5.2's order over numbers (NaN last) or strings, stable. An item to sort: its place, and its
 * key as a number in the same order. Where two numbers are the same the keys may still differ
 * (`exact` 0): a string's is eight of its bytes, an int's next to floats the float nearest to it. */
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

static inline int goes_before(const Order *o, Ranked a, Ranked b) {
    if (a.rank != b.rank) return a.rank < b.rank;
    if (o->exact) return 0;
    int c = 0;
    v2_order(o->keys[a.at], o->keys[b.at], "<", &c); /* (No error: they are all numbers or all strings. 2: two NaN.) */
    return c != 2 && (o->reverse ? c > 0 : c < 0);
}

/* The first m of the n, in order, and the others, in order too, into one. */
static void merge(const Order *o, Ranked *x, Ranked *tmp, size_t m, size_t n) {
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
    if (goes_before(o, x[m], x[m - 1])) merge(o, x, tmp, m, n);
}

/* By rank, equal ones as they were: a pass for each byte in which any two differ. 0, nothing done, when
 * there are too few for passes over 256 counts, or so few places (`back`) where one goes before the one
 * ahead of it that merging what lies between them is less work. */
static int byte_sort(Ranked *x, Ranked *tmp, size_t n, size_t back) {
    uint64_t differ = 0;
    for (size_t i = 1; i < n; i++) differ |= x[i].rank ^ x[0].rank;
    size_t passes = 0;
    for (int byte = 0; byte < 64; byte += 8) passes += (differ >> byte & 255) != 0;
    if (n < 32 * passes || back < (size_t)1 << passes >> 2) return 0;
    Ranked *from = x, *to = tmp;
    for (int byte = 0; byte < 64; byte += 8) {
        if (!(differ >> byte & 255)) continue;
        size_t at[256] = {0};
        for (size_t i = 0; i < n; i++) at[from[i].rank >> byte & 255]++;
        for (size_t b = 0, before = 0; b < 256; b++) {
            size_t here = at[b];
            at[b] = before;
            before += here;
        }
        for (size_t i = 0; i < n; i++) to[at[from[i].rank >> byte & 255]++] = from[i];
        Ranked *sorted = to;
        to = from;
        from = sorted;
    }
    if (from != x) memcpy(x, from, n * sizeof *x);
    return 1;
}

static void sort_texts(const Order *o, Ranked *x, Ranked *tmp, size_t n, int again);

/* What is in the opposite order, with no two the same. */
static void turn_around(Ranked *x, size_t n) {
    for (size_t a = 0, b = n - 1; a < b; a++, b--) {
        Ranked k = x[a];
        x[a] = x[b];
        x[b] = k;
    }
}

/* By rank, then those of one rank by their keys, `again` as below. `tmp` has room for n. */
static void sort_ranked(const Order *o, Ranked *x, Ranked *tmp, size_t n, int again) {
    size_t back = 0;
    for (size_t i = 1; i < n; i++) back += x[i].rank < x[i - 1].rank;
    if (back && back == n - 1) {
        turn_around(x, n);
    } else if (back && !byte_sort(x, tmp, n, back)) {
        merge_sort(&(Order){.exact = 1}, x, tmp, n);
    }
    for (size_t from = 0, to; !o->exact && from < n; from = to) {
        for (to = from + 1; to < n && x[to].rank == x[from].rank;) to++;
        if (to - from <= 16 || !again) merge_sort(o, x + from, tmp, to - from);
        else sort_texts(o, x + from, tmp, to - from, again - 1);
    }
}

/* Strings, all of one rank so far: by the eight bytes after what all of them begin with. Many that are the same there too go by
 * the next ones, up to `again` times. A few are only merged. Where they only go up or only go down for the first half or more
 * (a list that was sorted and got some more), what comes after that is sorted by itself, then both are merged. */
static void sort_texts(const Order *o, Ranked *x, Ranked *tmp, size_t n, int again) {
    if (n < 12) {
        merge_sort(o, x, tmp, n);
        return;
    }
    size_t i = 1;
    int down = goes_before(o, x[1], x[0]);
    while (i < n && goes_before(o, x[i], x[i - 1]) == down) i++;
    if (i >= n / 2) {
        if (down) turn_around(x, i);
        if (i == n) return;
        sort_texts(o, x + i, tmp, n - i, again);
        for (size_t k = i; k < n; k++) x[k].rank = x[0].rank;
        size_t from = 0;
        for (size_t to = i; from < to;) { /* (What of the first ones stays where it is.) */
            size_t mid = (from + to) / 2;
            if (goes_before(o, x[i], x[mid])) to = mid;
            else from = mid + 1;
        }
        merge(o, x + from, tmp, i - from, n - from);
        return;
    }
#define TEXT(i) ((const Str *)o->keys[x[i].at].o)
    const Str *first = TEXT(0);
    size_t same = first->len;
    for (i = 1; i < n; i++) {
        const Str *s = TEXT(i);
        if (s->len >= same && v2_same(s->p, first->p, same)) continue;
        size_t most = s->len < same ? s->len : same;
        same = 0;
        for (size_t by = 1024; by > 1; by /= 32)
            while (same + by <= most && v2_same(s->p + same, first->p + same, by)) same += by;
        while (same < most && s->p[same] == first->p[same]) same++;
    }
    for (i = 0; i < n; i++) {
        const Str *s = TEXT(i);
        uint64_t next = 0;
        memcpy(&next, s->p + same, s->len - same < 8 ? s->len - same : 8);
        next = __builtin_bswap64(next);
        x[i].rank = o->reverse ? ~next : next;
    }
#undef TEXT
    sort_ranked(o, x, tmp, n, again);
}

/* The error for keys that aren't all numbers or all strings. */
static int cannot_sort(List *keys) {
    V first = v2_it(keys, 0), other = first;
    for (size_t i = 0; i < keys->len; i++) {
        V k = v2_it(keys, i);
        if (V2_HANDLE(k)) return v2_handle_fail(k, "sorted(h)", "[...h].sort()", "table.sort(h)", "cannot sort a list containing handle (only numbers or strings)");
        if (k.t != T_INT && k.t != T_FLOAT && k.t != T_STR) return v2_fail("TypeError", "cannot sort a list containing %s (only numbers or strings)", v2_type_name(k));
        if ((other.t == T_STR) == (first.t == T_STR)) other = k;
    }
    return v2_fail("TypeError", "cannot sort a list mixing %s and %s", v2_type_name(first), v2_type_name(other));
}

/* The rank of each key, a number (of a string: 0); `ints`: they are all ints. */
static inline __attribute__((always_inline)) int rank(int form, const List *keys, int ints, int reverse, Ranked *x) {
    for (size_t i = 0; i < keys->len; i++) {
        V k = v2_it_as(form, keys, i);
        uint64_t r = ints ? (uint64_t)k.i ^ 1ull << 63 : k.t == T_STR ? 0 : float_rank(k.t == T_INT ? (double)k.i : k.f);
        x[i] = (Ranked){reverse ? ~r : r, i};
    }
    return 0;
}

/* What the n places of x name, of the `width` bytes each at `from`. */
static inline __attribute__((always_inline)) void pick(char *to, const char *from, const Ranked *x, size_t n, size_t width) {
    for (size_t i = 0; i < n; i++) memcpy(to + i * width, from + x[i].at * width, width);
}

int v2m_list_sort(V *self, V *a, int site, V *out) {
    int reverse;
    if (a[1].t != T_BOOL) return v2_fail("TypeError", "list.sort() argument 'reverse' must be a bool, got %s", v2_type_name(a[1]));
    reverse = (int)a[1].i;
    List *l = (List *)self->o, *items = l, *keys = l;
    if (a[0].t != T_NULL) {
        items = v2_list_part(l, 0, l->len); /* the key function may change l */
        keys = v2_list_new(items->len);
        for (size_t i = 0; i < items->len; i++) {
            V x = v2_it(items, i), y;
            if (v2_call_one(a[0], &x, site, &y)) {
                v2_decref_obj(&items->h);
                v2_decref_obj(&keys->h);
                return callback_failed("sort", a[0]);
            }
            keys->items[keys->len++] = y;
        }
        if (l->len != items->len) {
            v2_decref_obj(&items->h);
            v2_decref_obj(&keys->h);
            return v2_fail("ValueError", "list modified during sort()");
        }
    }
    size_t n = items->len, ints = keys->h.form == T_INT ? n : 0, floats = keys->h.form == T_FLOAT ? n : 0, texts = 0;
    for (size_t i = 0; i < n && !keys->h.form; i++) {
        int t = keys->items[i].t;
        ints += t == T_INT;
        floats += t == T_FLOAT;
        texts += t == T_STR;
    }
    int r = texts == n || ints + floats == n ? 0 : cannot_sort(keys);
    if (!r) {
        Ranked *ix = v2_alloc((n + 1) * sizeof *ix), *tmp = v2_alloc((n + 1) * sizeof *tmp);
        V2_BY_FORM(keys, rank, keys, ints == n, reverse, ix);
        const Order o = {keys->items, ints == n || floats == n, reverse};
        if (texts) sort_texts(&o, ix, tmp, n, 2);
        else sort_ranked(&o, ix, tmp, n, 0);
        if (l->h.form) {
            char *to = (char *)tmp;
            if (l->h.form == T_BOOL) pick(to, V2_NUMS(items), ix, n, sizeof(_Bool));
            else pick(to, V2_NUMS(items), ix, n, sizeof(double));
            memcpy(V2_NUMS(l), to, n * v2_width(l->h.form));
        } else {
            V *sorted = v2_arr(n * sizeof(V));
            for (size_t i = 0; i < n; i++) sorted[i] = items->items[ix[i].at];
            items->len = 0;
            for (size_t i = 0; i < l->len; i++) v2_dec(l->items[i]);
            if (n <= l->cap && l->items == OWN_ITEMS(l)) { /* (Where a program may look for them: V2_ITEM.) */
                if (n) memcpy(l->items, sorted, n * sizeof(V));
                v2_arr_free(sorted, n * sizeof(V));
                l->len = n;
            } else {
                v2_items_free(l);
                l->items = sorted;
                l->len = l->cap = n;
            }
        }
        free(ix);
        free(tmp);
    }
    if (items != l) v2_decref_obj(&items->h);
    if (keys != l) v2_decref_obj(&keys->h);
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
            V2_LIT(l->items[l->len], T_STR, d->e[i].k);
            l->len++;
        }
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

static inline __attribute__((always_inline)) int values(int form, const Dict *d, V *out) {
    List *l = form ? v2_nums_of(form, d->n) : v2_list_new(d->n);
    for (size_t i = 0; i < d->used; i++)
        if (d->e[i].k) {
            v2_inc(d->e[i].v);
            v2_put_as(form, l, l->len++, d->e[i].v);
        }
    v2_put(out, v2_obj(T_LIST, l));
    return 0;
}

int v2m_dict_values(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    return values(0, (const Dict *)self->o, out);
}

int v2_values_nums(V *self, V *a, int site, V *out, int form) {
    (void)a;
    (void)site;
    const Dict *d = (const Dict *)self->o;
    return form == T_INT ? values(T_INT, d, out) : form == T_FLOAT ? values(T_FLOAT, d, out) : values(T_BOOL, d, out);
}

int v2m_dict_get(V *self, V *a, int site, V *out) {
    (void)site;
    Str *k;
    if (v2_arg_str(a[0], "dict.get", "k", &k)) return 1;
    V *v = v2_dict_get((Dict *)self->o, k);
    v2_put(out, v ? *v : a[1]);
    v2_inc(*out);
    return 0;
}

int v2m_dict_remove(V *self, V *a, int site, V *out) {
    (void)site;
    Str *k;
    if (v2_arg_str(a[0], "dict.remove", "k", &k)) return 1;
    Dict *d = (Dict *)self->o;
    if (v2_dict_remove(d, k, out)) return 0;
    return v2_key_error(k, d);
}

int v2m_dict_copy(V *self, V *a, int site, V *out) {
    (void)a;
    (void)site;
    v2_put(out, v2_obj(T_DICT, v2_dict_copy((Dict *)self->o)));
    return 0;
}
