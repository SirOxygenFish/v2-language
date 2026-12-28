/* Members, indexing, slicing, `op=`, iteration and f-strings (INTERNALS 5.3-5.5, 5.8). */
#include "v2rt.h"

#include <math.h>
#include <stdio.h>
#include <stdlib.h>

static int has_method(const MTable *t, const char *n) {
    for (int i = 0; t && i < t->n; i++)
        if (!strcmp(t->m[i].name->p, n)) return 1;
    return 0;
}

static int in(const char *n, const char *const *list) {
    for (; *list; list++)
        if (!strcmp(n, *list)) return 1;
    return 0;
}

/* What V2 writes for a Python or JavaScript member name (5.9), or NULL. */
const char *v2_habit(V o, const char *n, Buf *own) {
    static const char *const in_a_block[] = {"capitalize", "title", "isalpha", "isalnum", "isupper", "islower", "isspace", "swapcase", "zfill", "casefold", NULL};
    int str = o.t == T_STR, list = o.t == T_LIST, dict = o.t == T_DICT;
    if (str && in(n, in_a_block)) {
        v2_buf_fmt(own, "V2's strings don't have it: do it in a block, as in @py(s) { s.%s(%s) }", n, strcmp(n, "zfill") ? "" : "5");
        return own->p;
    }
    int sized = str || list || dict || o.t == T_BYTES, seq = str || list;
#define IS(...) in(n, (const char *const[]){__VA_ARGS__, NULL})
    if (list && IS("max", "min", "sum")) {
        v2_buf_fmt(own, "V2 writes %s(xs)", n);
        return own->p;
    }
    if (sized && IS("length", "size", "len", "__len__")) return "V2 writes len(x)";
    if (sized && IS("is_empty", "isEmpty", "empty")) return "V2 writes len(x) == 0";
    if (seq && IS("includes", "contains", "__contains__")) return "V2 writes item in x";
    if (list && IS("find", "findIndex", "some", "every", "any", "all")) return "V2 writes xs.filter(f) (its first item: xs.filter(f)[0]), or xs.index_of(x) for a value";
    if (seq && IS("indexOf", "index", "find")) return "did you mean 'index_of'?";
    if (IS("toString", "__str__", "to_string")) return o.t == T_BYTES ? "V2 writes x.decode()" : "V2 writes str(x)";
    if (list && IS("append", "add", "push_back")) return "did you mean 'push'?";
    if (list && IS("extend", "concat", "addAll")) return "V2 joins lists with +";
    if (list && IS("first", "last", "at")) return "V2 reads an item with xs[i], and the last one with xs[-1]";
    if (list && IS("shift", "pop_front", "popleft")) return "V2 takes the first item with xs.pop(0)";
    if (list && IS("unshift", "prepend", "push_front")) return "V2 puts an item first with xs.insert(0, item)";
    if (list && IS("reduce", "fold")) return "V2 writes a loop: for item in x { total += item }";
    if (list && IS("enumerate", "entries")) return "V2 loops over places and items with for i, item in x { ... }";
    if (list && IS("forEach", "each", "for_each")) return "V2 loops with for item in x { ... }";
    if (list && IS("sorted")) return "did you mean 'sort'?";
    if (list && IS("reversed")) return "did you mean 'reverse'?";
    if (list && IS("remove", "splice")) return "V2 removes the item at an index with xs.pop(i) (xs.index_of(x) finds it), or keeps the others with xs.filter(y => y != x)";
    if (list && IS("count")) return "V2 counts with len(xs.filter(y => y == x))";
    if ((list || dict) && IS("clear")) return "V2 starts over with a new one: xs = [] (or d = {})";
    if (str && IS("ljust", "rjust", "center", "padEnd", "padStart")) return "V2 pads with \" \" * n, as in s + \" \" * (10 - len(s))";
    if (str && IS("isdigit", "isnumeric", "isdecimal")) return "V2 checks for a number by converting it: try { int(s) } catch e { ... }";
    if (str && IS("count")) return "V2 counts a piece of text with len(s.split(piece)) - 1";
    if (str && IS("chars", "toCharArray")) return "V2 loops over a string's characters with for ch in s";
    if (str && IS("charAt", "char_at", "at")) return "V2 reads a character with s[i]";
    if (str && IS("repeat")) return "V2 repeats with *, as in \"ab\" * 3";
    if (str && IS("concat", "append")) return "V2 joins strings with +";
    if (str && IS("parse", "to_int", "toInt", "to_i")) return "V2 writes int(s) or float(s)";
    if (str && IS("toUpperCase", "uppercase")) return "did you mean 'upper'?";
    if (str && IS("toLowerCase", "lowercase")) return "did you mean 'lower'?";
    if (str && IS("strip", "trimStart", "trimEnd", "lstrip", "rstrip")) return "did you mean 'trim'?";
    if (str && IS("startsWith", "startswith")) return "did you mean 'starts_with'?";
    if (str && IS("endsWith", "endswith")) return "did you mean 'ends_with'?";
    if (str && IS("splitlines")) return "did you mean 'lines'?";
    if (str && IS("format")) return "V2 strings fill in ${…}: \"${x}\"";
    if (str && IS("join")) return "V2 joins a list with xs.join(sep)";
    if (seq && IS("slice", "substring", "substr", "subList", "take", "skip", "drop")) return "V2 slices with x[a:b], as in xs[0:3]";
    if (dict && IS("items", "entries")) return "V2 loops over a dict with for key, value in d { ... }";
    if (dict && IS("has", "has_key", "hasOwnProperty", "containsKey")) return "V2 writes key in d";
    if (dict && IS("pop", "delete")) return "did you mean 'remove'?";
    if (dict && IS("set", "put", "insert", "update", "setdefault")) return "V2 sets a key with d[key] = value";
#undef IS
    return NULL;
}

/* `int has no field 'x'` with what V2 writes instead (5.5, 5.9). */
int v2_no_member(V o, const char *what, const char *n) {
    Buf b = {0};
    v2_buf_fmt(&b, "%s has no %s '%s'", v2_type_name(o), what, n);
    if (o.t == T_FUNC && ((Func *)o.o)->bi && !strcmp(((Func *)o.o)->bi->name->p, "time") &&
        in(n, (const char *const[]){"time", "sleep", "perf_counter", "monotonic", NULL})) {
        v2_buf_str(&b, " — time() is V2's own function: call it, as in time() for the seconds, and sleep(1) to wait");
    } else if (!strcmp(what, "field") && has_method(v2_methods_of(o), n)) {
        v2_buf_fmt(&b, ": %s is a method, so call it, as in x.%s()", n, n);
    } else {
        Buf own = {0};
        const char *h = v2_habit(o, n, &own);
        if (h) v2_buf_fmt(&b, " — %s", h);
        free(own.p);
    }
    int r = v2_fail("TypeError", "%s", b.p);
    free(b.p);
    return r;
}

/* KeyError: key 'nmae' not found — did you mean 'name'? (5.5); the text as it is, NULs too. */
static int key_error(const char *key, size_t klen, Dict *d) {
    const char **keys = v2_alloc((d->n + 1) * sizeof(char *));
    size_t *lens = v2_alloc((d->n + 1) * sizeof(size_t));
    int n = 0;
    for (size_t i = 0; i < d->used; i++)
        if (d->e[i].k) {
            keys[n] = d->e[i].k->p;
            lens[n++] = d->e[i].k->len;
        }
    int s = v2_did_you_mean_n(key, klen, keys, lens, n);
    Buf b = {0};
    v2_buf_str(&b, "key '");
    v2_buf_add(&b, key, klen);
    v2_buf_str(&b, "' not found");
    if (s >= 0) {
        v2_buf_str(&b, " — did you mean '");
        v2_buf_add(&b, keys[s], lens[s]);
        v2_buf_str(&b, "'?");
    }
    free(keys);
    free(lens);
    return v2_fail_str("KeyError", v2_buf_take(&b));
}

int v2_key_error(Str *key, Dict *d) { return key_error(key->p, key->len, d); }

static int member_key_error(Str *name, Dict *d) {
    const char *key = name->p;
    key_error(key, name->len, d);
    if (has_method(&v2_prog->methods[T_DICT - T_STR], key)) {
        Buf h = {0};
        v2_buf_fmt(&h, "%s is a method of dicts, so call it, as in d.%s()", key, key);
        v2_set_hint(h.p);
        free(h.p);
        return 1;
    }
    if (key[0] != '_') return 1;
    Str *m = v2_err->msg;
    Buf b = {0};
    v2_buf_add(&b, m->p, m->len);
    v2_buf_str(&b, " (an imported .v2 file keeps names that start with _ to itself)");
    v2_err->msg = v2_buf_take(&b);
    v2_decref_obj(&m->h);
    return 1;
}

/* o.name, o borrowed (5.5) */
static int member(V o, Str *name, V *out) {
    const char *n = name->p;
    switch (o.t) {
    case T_DICT: {
        V *v = v2_dict_get((Dict *)o.o, name);
        if (!v) return member_key_error(name, (Dict *)o.o);
        v2_put(out, *v);
        v2_inc(*out);
        return 0;
    }
    case T_ERROR: return v2_error_field((Err *)o.o, name, out);
    case T_NULL: return v2_fail("TypeError", "cannot read '%s' of null (use ?.)", n);
    }
    return v2_no_member(o, "field", n);
}

/* A foreign value's member, a handle's or a function's of the runtime a program with blocks
 * carries (an imported class's is its object's), is the runtime's to read and set (23.6). */
int v2_member(V *o, Str *name, int site, V *out) {
    V r;
    if (V2_FOREIGN(*o) ? v2_foreign_member(*o, name, site, &r) : member(*o, name, &r)) {
        v2_rel(o);
        return v2_raise(site);
    }
    v2_rel(o);
    v2_put(out, r);
    return 0;
}

int v2_member_old(V *o, Str *name, int site, V *out) {
    if (V2_FOREIGN(*o)) return v2_foreign_member(*o, name, site, out);
    if (member(*o, name, out)) return v2_raise(site);
    return 0;
}

static int set_member(V o, Str *name, V *v) {
    const char *n = name->p;
    switch (o.t) {
    case T_DICT:
        name->h.rc++;
        v2_dict_set((Dict *)o.o, name, *v);
        v->t = T_NULL;
        return 0;
    case T_STR:
    case T_BYTES: return v2_fail("TypeError", "%s is immutable", v2_type_name(o));
    case T_ERROR: return v2_fail("TypeError", "error values are read-only");
    case T_NULL: return v2_fail("TypeError", "cannot set '%s' of null", n);
    }
    return v2_fail("TypeError", "%s has no field '%s'", v2_type_name(o), n);
}

int v2_set_member(V *o, Str *name, V *v, int site) {
    int r = V2_FOREIGN(*o) ? v2_foreign_set_member(*o, name, *v, site) : set_member(*o, name, v);
    v2_rel(v);
    v2_rel(o);
    return r ? v2_raise(site) : 0;
}

/* -- indexing (5.4, 5.5) --------------------------------------------------------------------- */

static int index_of(V k, const char *what, int64_t *i) {
    if (k.t == T_INT) {
        *i = k.i;
        return 0;
    }
    return v2_fail_hint("TypeError", v2_whole(k), "%s index must be an int, got %s", what, v2_type_name(k));
}

static int index_error(const char *what, int64_t i, size_t len) {
    return v2_fail("IndexError", "%s index %lld out of range (length %zu)", what, (long long)i, len);
}

static int do_index(V o, V k, V *out) {
    int64_t i;
    size_t n;
    switch (o.t) {
    case T_LIST: {
        List *l = (List *)o.o;
        if (index_of(k, "list", &i)) return 1;
        if (!v2_place(i, l->len, &n)) return index_error("list", i, l->len);
        v2_put(out, v2_it(l, n));
        v2_inc(*out);
        return 0;
    }
    case T_STR: {
        Str *s = (Str *)o.o;
        if (index_of(k, "string", &i)) return 1;
        Str *c = v2_char_of(s, i);
        if (!c) return index_error("string", i, (size_t)v2_str_chars(s));
        v2_put(out, v2_str(c));
        return 0;
    }
    case T_BYTES: {
        Bytes *b = (Bytes *)o.o;
        if (index_of(k, "bytes", &i)) return 1;
        if (!v2_place(i, b->len, &n)) return index_error("bytes", i, b->len);
        v2_put(out, v2_int(b->p[n]));
        return 0;
    }
    case T_DICT: {
        if (k.t != T_STR) return v2_fail("TypeError", "dict keys must be str, got %s", v2_type_name(k));
        Str *key = (Str *)k.o;
        V *v = v2_dict_get((Dict *)o.o, key);
        if (!v) {
            key_error(key->p, key->len, (Dict *)o.o);
            if (!memmem(v2_err->msg->p, v2_err->msg->len, "did you mean", 12))
                v2_set_hint("when a key may be missing, read it with d.get(k, default), as in counts[w] = counts.get(w, 0) + 1, or test it first with k in d");
            return 1;
        }
        v2_put(out, *v);
        v2_inc(*out);
        return 0;
    }
    case T_NULL: return v2_fail("TypeError", "cannot index null");
    }
    return v2_fail("TypeError", "cannot index %s", v2_type_name(o));
}

Str *v2_char_far(Str *s, int64_t i) {
    size_t n;
    if (!v2_place(i, (size_t)v2_str_chars(s), &n)) return NULL;
    size_t a = v2_str_byte(s, (int64_t)n), b = a + 1;
    while (b < s->len && ((unsigned char)s->p[b] & 0xC0) == 0x80) b++;
    return v2_str_char(s->p + a, b - a);
}

V *v2_slot_slow(Dict *d, const Str *k, uint32_t *at) {
    V *v = v2_dict_get(d, (Str *)k);
    if (v) *at = (uint32_t)((DEnt *)((char *)v - offsetof(DEnt, v)) - d->e);
    return v;
}

int v2_index_slow(V *o, V *k, int site, int nh, int flags, V *out) {
    V r;
    if (V2_HANDLE(*o)) {
        int e = v2_foreign_index(*o, *k, site, &r);
        v2_rel(k);
        v2_rel(o);
        if (!e) *out = r;
        return e;
    }
    if (do_index(*o, *k, &r)) {
        if (o->t == T_NULL && nh >= 0) v2_set_hint(v2_prog->hints[nh]);
        int index_err = !strcmp(v2_err->kind->p, "IndexError");
        if ((flags & 2) && index_err) {
            Buf h = {0};
            v2_buf_fmt(&h, "the script was given fewer arguments: use args().get(%lld, \"default\") for one that may be missing, or check len(args()) first", (long long)k->i);
            v2_set_hint(h.p);
            free(h.p);
        }
        if ((flags & 1) && o->t == T_LIST && index_err) v2_set_hint("xs.get(i, default) gives a default past the end; or check len(xs) first");
        v2_rel(k);
        v2_rel(o);
        return v2_raise(site);
    }
    v2_rel(k);
    v2_rel(o);
    v2_put(out, r);
    return 0;
}

int v2_index_old(V *o, V *k, int site, V *out) {
    if (V2_HANDLE(*o)) return v2_foreign_index(*o, *k, site, out);
    if (do_index(*o, *k, out)) return v2_raise(site);
    return 0;
}

/* Why `o[k] = v` isn't done: v2_set_index and v2_set_index_slow have done what can be. */
static int no_set_index(V o, V k) {
    int64_t i;
    switch (o.t) {
    case T_LIST: return index_of(k, "list", &i) ? 1 : index_error("list", i, ((List *)o.o)->len);
    case T_DICT: return v2_fail("TypeError", "dict keys must be str, got %s", v2_type_name(k));
    case T_STR: return v2_fail_hint("TypeError", "build a new string instead, as in s = s[0:i] + \"a\" + s[i + 1:]", "str is immutable");
    case T_BYTES: return v2_fail("TypeError", "bytes is immutable");
    case T_ERROR: return v2_fail("TypeError", "error values are read-only");
    case T_NULL: return v2_fail("TypeError", "cannot index null");
    }
    return v2_fail("TypeError", "cannot index %s", v2_type_name(o));
}

int v2_set_index_slow(V *o, V *k, V *v, int site) {
    if (o->t == T_DICT && k->t == T_STR) {
        v2_dict_set((Dict *)o->o, (Str *)k->o, *v);
        v->t = k->t = T_NULL;
        v2_rel(o);
        return 0;
    }
    int r = V2_HANDLE(*o) ? v2_foreign_set_index(*o, *k, *v, site) : no_set_index(*o, *k);
    v2_rel(v);
    v2_rel(k);
    v2_rel(o);
    return r ? v2_raise(site) : 0;
}

int v2_no_item(const V *o, int64_t i, int site, int nh, int flags) {
    V x, k = v2_int(i), none;
    v2_copy(o, &x);
    return v2_index_slow(&x, &k, site, nh, flags, &none);
}

int v2_no_key(const V *o, Str *k, int site, int nh, int member) {
    V x, key = v2_str(k), none;
    v2_copy(o, &x);
    if (member) return v2_member(&x, k, site, &none);
    k->h.rc++;
    return v2_index_slow(&x, &key, site, nh, 1, &none);
}

int v2_no_place(const V *o, int64_t i, int site) {
    V x, k = v2_int(i), none = V2_NULLV;
    v2_copy(o, &x);
    return v2_set_index_slow(&x, &k, &none, site);
}

int v2_no_set(const V *o, Str *k, int site, int member) {
    V x, key = v2_str(k), none = V2_NULLV;
    v2_copy(o, &x);
    if (member) return v2_set_member(&x, k, &none, site);
    k->h.rc++;
    return v2_set_index_slow(&x, &key, &none, site);
}

int v2_no_pop(int site) {
    v2_fail("IndexError", "pop from empty list");
    return v2_raise(site);
}

/* x[a:b] like Python (5.4) */
static size_t bound(const V *v, size_t none, size_t len) {
    if (v->t == T_EMPTY) return none;
    int64_t b = v->i < 0 ? v->i + (int64_t)len : v->i;
    return b < 0 ? 0 : (uint64_t)b < len ? (size_t)b : len;
}

int v2_slice(V *o, V *lo, V *hi, int site, V *out) {
    const V *bad = lo->t != T_EMPTY && lo->t != T_INT ? lo : hi->t != T_EMPTY && hi->t != T_INT ? hi : NULL;
    int r = 0;
    V res = V2_NULLV;
    if (bad) {
        r = v2_fail_hint("TypeError", v2_whole(*bad), "slice bounds must be int, got %s", v2_type_name(*bad));
    } else if (o->t == T_LIST) {
        List *l = (List *)o->o;
        size_t x = bound(lo, 0, l->len), y = bound(hi, l->len, l->len);
        if (y < x) y = x;
        res = v2_obj(T_LIST, v2_list_part(l, x, y - x));
    } else if (o->t == T_BYTES) {
        Bytes *bs = (Bytes *)o->o;
        size_t x = bound(lo, 0, bs->len), y = bound(hi, bs->len, bs->len);
        if (y < x) y = x;
        res = v2_obj(T_BYTES, v2_bytes_new(bs->p + x, y - x));
    } else if (o->t == T_STR) {
        Str *s = (Str *)o->o;
        size_t len = (size_t)v2_str_chars(s);
        size_t x = bound(lo, 0, len), y = bound(hi, len, len);
        if (y < x) y = x;
        size_t p = v2_str_byte(s, (int64_t)x), q = v2_str_byte(s, (int64_t)y);
        Str *n = v2_str_new(s->p + p, q - p);
        n->chars = (int64_t)(y - x);
        res = v2_str(n);
    } else if (V2_HANDLE(*o)) {
        /* A native pointer's bytes, or the reason (the bounds are ints or nothing here). */
        V ends[2] = {lo->t == T_EMPTY ? (V)V2_NULLV : *lo, hi->t == T_EMPTY ? (V)V2_NULLV : *hi};
        V pair = v2_obj(T_LIST, v2_list_from(ends, 2));
        r = v2_foreign_slice(*o, pair, site, &res);
        v2_rel(&pair);
        v2_rel(o);
        if (!r) *out = res;
        return r;
    } else {
        r = v2_fail("TypeError", "cannot slice %s", v2_type_name(*o));
    }
    if (lo->t != T_EMPTY) v2_rel(lo);
    if (hi->t != T_EMPTY) v2_rel(hi);
    v2_rel(o);
    if (r) return v2_raise(site);
    v2_put(out, res);
    return 0;
}

/* -- x op= y (5.3) ------------------------------------------------------------------------------ */

static int plus_str(int op, V *old, V *rhs) { return op == OP_ADD && old->t == T_STR && rhs->t == T_STR; }

/* `x += piece` of two strings where the slot still holds x: added there (5.10), 1; else 0 and
 * nothing is done. */
static inline __attribute__((always_inline)) int append_here(V *slot, V *old, V *rhs) {
    if (!slot || slot->t != T_STR || slot->konst || slot->o != old->o) return 0;
    v2_rel(old);
    Str *piece = (Str *)rhs->o;
    v2_str_append(slot, piece->p, piece->len);
    v2_rel(rhs);
    return 1;
}

int v2_compound_slot(V *s, int op, int opsite, V *old, V *rhs) {
    if (plus_str(op, old, rhs) && append_here(s, old, rhs)) return 0;
    V r;
    if (v2_bin(op, old, rhs, opsite, -1, -1, &r)) return 1;
    if (v2_rset(s, &r) == 0) return 0;
    *rhs = r;
    return 2;
}

/* -- by-name paths with scopes of C variables open (23.2) --------------------------------------- */

/* Frames for them (their slots moved in), the innermost returned, on env: what the walker's
 * frames would be, for 5.6's by-name paths and 5.9's names in reach; then the slots back. */
static Frame *regs_in(Frame *env, const RegScopes *rs, V *L, V *a) {
    Frame *f = env;
    for (int k = 0; k < rs->n; k++) {
        size_t args = k ? 0 : (size_t)rs->args;
        f = v2_frame(rs->l[k], f);
        if (args) memcpy(f->s, a, args * sizeof(V)); /* (else a may be NULL) */
        memcpy(f->s + args, L + rs->base[k], ((size_t)f->l->n - args) * sizeof(V));
#ifdef V2_DEBUG
        for (int i = (int)args; i < f->l->n; i++)
            if (f->s[i].konst == V2_LENT) f->s[i].w = T_NULL;
#endif
    }
    return f;
}

static void regs_out(Frame *f, const RegScopes *rs, V *L, V *a) {
    for (int k = rs->n - 1; k >= 0; k--) {
        size_t args = k ? 0 : (size_t)rs->args;
        if (args) memcpy(a, f->s, args * sizeof(V));
#ifdef V2_DEBUG
        for (int i = (int)args; i < f->l->n; i++)
            if (L[(size_t)rs->base[k] + i - args].konst == V2_LENT) f->s[i] = L[(size_t)rs->base[k] + i - args];
#endif
        memcpy(L + rs->base[k], f->s + args, ((size_t)f->l->n - args) * sizeof(V));
        for (int i = 0; i < f->l->n; i++) f->s[i].t = T_EMPTY;
        Frame *p = f->parent;
        v2_leave(f);
        f = p;
    }
}

#define ON_FRAMES(call)                                 \
    Frame *R = rs ? regs_in(env, rs, L, a) : env;       \
    int e_ = (call);                                    \
    if (rs) regs_out(R, rs, L, a);                      \
    return e_

int v2_lookup_r(Frame *env, const RegScopes *rs, V *L, V *a, int name, V *out) { ON_FRAMES(v2_lookup(R, name, 0, out)); }

int v2_assign_name_r(Frame *env, const RegScopes *rs, V *L, V *a, V *v, int name) { ON_FRAMES(v2_assign_name(R, v, name)); }

int v2_get_old_r(Frame *env, const RegScopes *rs, V *L, V *a, int name, V *out) { ON_FRAMES(v2_lookup(R, name, 1, out)); }

int v2_compound_store_r(Frame *env, const RegScopes *rs, V *L, V *a, int op, int opsite, int name, V *old, V *rhs) {
    V r;
    if (v2_binop(op, old, rhs, opsite, -1, -1, &r)) return 1;
    return v2_assign_name_r(env, rs, L, a, &r, name);
}

int v2_compound_r(Frame *env, const RegScopes *rs, V *L, V *a, V *s, int op, int opsite, int name, V *old, V *rhs) {
    int c = v2_compound_slot(s, op, opsite, old, rhs);
    return c != 2 ? c : v2_assign_name_r(env, rs, L, a, rhs, name);
}

int v2_compound_member(V *o, Str *name, int op, int site, int opsite, V *old, V *rhs) {
    if (o->t == T_DICT && plus_str(op, old, rhs) && append_here(v2_dict_get((Dict *)o->o, name), old, rhs)) {
        v2_rel(o);
        return 0;
    }
    V r;
    if (v2_binop(op, old, rhs, opsite, -1, -1, &r)) {
        v2_rel(o);
        return 1;
    }
    return v2_set_member(o, name, &r, site);
}

int v2_compound_index(V *o, V *k, int op, int site, int opsite, V *old, V *rhs) {
    if (plus_str(op, old, rhs)) {
        V *slot = NULL;
        size_t n;
        if (o->t == T_LIST && k->t == T_INT && v2_place(k->i, ((List *)o->o)->len, &n)) slot = &((List *)o->o)->items[n];
        if (o->t == T_DICT && k->t == T_STR) slot = v2_dict_get((Dict *)o->o, (Str *)k->o);
        if (append_here(slot, old, rhs)) {
            v2_rel(k);
            v2_rel(o);
            return 0;
        }
    }
    V r;
    if (v2_binop(op, old, rhs, opsite, -1, -1, &r)) {
        v2_rel(k);
        v2_rel(o);
        return 1;
    }
    return v2_set_index(o, k, &r, site);
}

/* -- iteration (5.8) ---------------------------------------------------------------------------- */

enum { IT_LIST, IT_DICT, IT_STR, IT_BYTES, IT_RANGE, IT_FOREIGN, IT_LINES };
_Static_assert(IT_FOREIGN == V2_IT_FOREIGN && IT_LIST == 0, "v2rt.h's V2_IT_FOREIGN and v2_iter_next");

int v2_iter_init(V *x, Iter *it, int site, int hint, const char *pairs, const char *pairs_hint) {
    it->i = 0;
    if (pairs && (V2_HANDLE(*x) || x->t == T_LIST)) {
        v2_fail_hint("TypeError", pairs_hint, "%s", pairs);
        v2_rel(x);
        return v2_raise(site);
    }
    /* (A handle's items come from its language as the loop goes: 11.4.) */
    if (V2_HANDLE(*x)) {
        v2_foreign_iter(it, site);
        return 0;
    }
    switch (x->t) {
    case T_LIST: {
        List *l = (List *)x->o;
        it->kind = IT_LIST;
        it->n = l->len;
        if (l->h.rc == 1) return 0; /* the loop's own already */
        List *snap = v2_list_part(l, 0, l->len);
        v2_rel(x);
        *x = v2_obj(T_LIST, snap);
        return 0;
    }
    case T_DICT: {
        Dict *d = (Dict *)x->o;
        List *snap = v2_list_new(d->n * 2);
        for (size_t i = 0; i < d->used; i++) {
            if (!d->e[i].k) continue;
            d->e[i].k->h.rc++;
            V2_LIT(snap->items[snap->len], T_STR, d->e[i].k);
            snap->len++;
            v2_inc(d->e[i].v);
            snap->items[snap->len++] = d->e[i].v;
        }
        v2_rel(x);
        *x = v2_obj(T_LIST, snap);
        it->kind = IT_DICT;
        it->n = snap->len / 2;
        return 0;
    }
    case T_STR:
        it->kind = IT_STR;
        it->n = 0; /* the character's index; i is its byte */
        return 0;
    case T_BYTES:
        it->kind = IT_BYTES;
        it->n = ((Bytes *)x->o)->len;
        return 0;
    }
    if (x->t == T_INT) {
        Buf h = {0};
        v2_buf_fmt(&h, "to count, write for i in 0..%lld (0 up to %lld)", (long long)x->i, (long long)(int64_t)((uint64_t)x->i - 1));
        v2_fail_hint("TypeError", h.p, "cannot iterate over int");
        free(h.p);
    } else if (x->t == T_NULL && hint >= 0) {
        v2_fail_hint("TypeError", v2_prog->hints[hint], "cannot iterate over null");
    } else {
        v2_fail("TypeError", "cannot iterate over %s", v2_type_name(*x));
    }
    v2_rel(x);
    return v2_raise(site);
}

int v2_iter_lines(const V *x, Iter *it) {
    it->kind = IT_LINES;
    it->i = it->n = 0;
    return x->t == T_STR;
}

Str *v2_next_char_far(const Str *s, Iter *it) {
    size_t start = it->i, end = start + 1;
    while (end < s->len && ((unsigned char)s->p[end] & 0xC0) == 0x80) end++;
    it->i = end;
    it->n++;
    return v2_str_char(s->p + start, end - start);
}

int v2_iter_next_slow(V *x, Iter *it, int two, V *a, V *b) {
    if (V2_CARRY && it->kind == IT_FOREIGN) return v2_foreign_next(x, it, two, a, b);
    switch (it->kind) {
    case IT_DICT: {
        if (it->i >= it->n) return 0;
        List *l = (List *)x->o;
        V k = l->items[2 * it->i], v = l->items[2 * it->i + 1];
        l->items[2 * it->i] = V2_NULLV;
        l->items[2 * it->i + 1] = V2_NULLV;
        if (two) {
            v2_put(a, k);
            v2_put(b, v);
        } else {
            v2_put(b, k);
            v2_dec(v);
        }
        it->i++;
        return 1;
    }
    case IT_STR:
    case IT_LINES: {
        Str *s = (Str *)x->o;
        if (it->i >= s->len) return 0;
        if (two) V2_SET(*a, T_INT, i, (int64_t)it->n);
        v2_put(b, v2_str(it->kind == IT_STR ? v2_next_char(s, it) : v2_next_line(s, it)));
        return 1;
    }
    case IT_RANGE: {
        if (it->i >= it->n) return 0;
        /* start + i * step, which stays in range for every item (no step past the last) */
        V2_SET(*b, T_INT, i, (int64_t)((__int128)it->a + (__int128)it->i * it->step));
        if (two) V2_SET(*a, T_INT, i, (int64_t)it->i);
        it->i++;
        return 1;
    }
    case IT_BYTES: {
        if (it->i >= it->n) return 0;
        V2_SET(*b, T_INT, i, ((Bytes *)x->o)->p[it->i]);
        if (two) V2_SET(*a, T_INT, i, (int64_t)it->i);
        it->i++;
        return 1;
    }
    }
    return 0;
}

int v2_range_iter(V *args, int n, Iter *it) {
    int64_t start, step;
    uint64_t count;
    int r = v2_range_bounds(args, n, &start, &step, &count);
    for (int k = 0; k < n; k++) v2_rel(&args[k]);
    if (r) return 1;
    it->kind = IT_RANGE;
    it->i = 0;
    it->n = (size_t)count;
    it->a = start;
    it->step = step;
    return 0;
}

/* -- f-strings (5.4) ---------------------------------------------------------------------------- */

int v2_fstr_text(V *v, int fixed, int site) {
    if (fixed < 0) return v2_str_of(v, site, v);
    Buf b = {0};
    if (v->t == T_INT) {
        v2_buf_int(&b, v->i);
        if (fixed > 0) {
            v2_buf_add(&b, ".", 1);
            for (int i = 0; i < fixed; i++) v2_buf_add(&b, "0", 1);
        }
    } else if (v->t == T_FLOAT) {
        if (isfinite(v->f)) v2_buf_fmt(&b, "%.*f", fixed, v->f);
        else v2_float_text(&b, v->f);
    } else {
        if (V2_HANDLE(*v)) v2_number_fail(*v, 0, "the :.%df format needs a number, got handle", fixed);
        else v2_fail("TypeError", "the :.%df format needs a number, got %s", fixed, v2_type_name(*v));
        v2_rel(v);
        return v2_raise(site);
    }
    v2_rel(v);
    v2_put(v, v2_str(v2_buf_take(&b)));
    return 0;
}
