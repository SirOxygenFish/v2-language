/* v2rt: the runtime of a built V2 program (INTERNALS ch. 23). The generated C includes this
 * file; the runtime's own files are compiled with it. C11 and libc only.
 *
 * Conventions:
 * - A value is a `V`: a tag and a payload. Strings, bytes, lists, dicts, functions, errors (and
 *   frames, which are no value) are reference-counted objects.
 * - A function that can fail returns 0 for success and 1 for an error, which it leaves in
 *   `v2_err`. One that takes `V *` inputs consumes them, on success and on failure alike (it
 *   sets them to null), unless its comment says it borrows them; its output may be one of its
 *   inputs.
 * - `site` is an index into the program's table of places (file, line, column, the source line
 *   with its caret): where an error that has no place yet is placed. */
#ifndef V2RT_H
#define V2RT_H

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

enum {
    T_NULL = 0, T_BOOL, T_INT, T_FLOAT,
    T_STR, T_BYTES,
    T_FOREIGN, /* a value that stays in the runtime the program carries (23.6): holds nothing here, as a str */
    T_LIST, T_DICT, T_FUNC, T_ERROR,
    T_FRAME, /* an object kind only, never a value's tag */
    T_EMPTY = 15 /* a slot not declared yet */
};
#define V2_ISOBJ(t) ((unsigned)((t) - T_STR) <= (unsigned)(T_ERROR - T_STR))

/* A program with blocks is built with V2_CARRIED: it is loaded by the V2 runtime it carries
 * (23.6), which runs its blocks. Without it there is no foreign value and no host.c: every
 * `V2_FOREIGN(v)` is 0, and what it guards is not in the program. */
#ifdef V2_CARRIED
#define V2_CARRY 1
#else
#define V2_CARRY 0
#endif
#define V2_FOREIGN(v) (V2_CARRY && (v).t == T_FOREIGN)
/* A handle: a foreign value that isn't a function. */
#define V2_HANDLE(v) (V2_FOREIGN(v) && !((Foreign *)(v).o)->func)

typedef struct Obj {
    int64_t rc;
    union {
        struct {
            uint8_t kind;
            uint8_t gc; /* the cycle collector's colour and flags */
            uint8_t small; /* value.c: its size in 16 bytes, 0 when malloc gave it */
            uint8_t form; /* of a list: 0 when its items are `V`s, else the tag of all of them (`V2_NUMS`) */
            uint32_t at; /* a marked container: its place in gc.c's roots; a string or bytes that malloc gave: its size as `small`; another string: its hash, once a dict asked */
        };
        uint64_t head; /* the four at once, for a new one */
    };
} Obj;
#define V2_HEAD(kind, small) ((uint64_t)(kind) | (uint64_t)(small) << 16)

/* The count of what is never freed. A string or bytes written in the program isn't counted up where it
 * is used, only down where that goes: half of this many times is more than a program can. */
#define V2_IMMORTAL (INT64_C(1) << 60)

typedef struct V {
    union {
        struct {
            uint8_t t;
            uint8_t konst; /* in a slot: declared with const */
            uint8_t pad[6];
        };
        uint64_t w; /* the tag, konst 0, written as one word: a value copied right after a one-byte write stalls */
    };
    union {
        int64_t i;
        double f;
        Obj *o;
    };
} V;

typedef struct Str {
    Obj h;
    size_t len;    /* bytes */
    size_t cap;    /* 0: the text is inline or static; else p's own allocation's size */
    int64_t chars; /* characters, -1 not counted yet */
    char *p;       /* UTF-8, NUL after it */
} Str;

typedef struct Bytes {
    Obj h;
    size_t len;
    uint8_t *p;
} Bytes;

typedef struct List {
    Obj h;
    size_t len, cap;
    V *items;
} List;
/* A list that the build found to hold nothing but ints, floats or bools has them as C's numbers (INTERNALS 23.2):
 * `long long`, `double` or `_Bool`, none of them the type of a field of the list, so that the C compiler knows that a
 * store of an item changes none. What takes them for `V`s doesn't get far in a debug build. */
#ifdef V2_DEBUG
#define V2_OFF (INT64_C(1) << 62)
#define V2_HIDE(p) ((V *)((uintptr_t)(p) + V2_OFF))
#define V2_NUMS(l) ((void *)((uintptr_t)(l)->items - V2_OFF))
void v2_fits(int form, int got); /* aborts unless what goes into a list of that form is of it */
#else
/* (Not through a number: the C compiler would know less of where the items are.) */
#define V2_HIDE(p) ((V *)(p))
#define V2_NUMS(l) ((void *)(l)->items)
#endif
#define V2_AS(T, p) (*(T *)(p))
/* The kind of a new list of the form, for its head; and the bytes that an item takes. */
#define V2_LIST_OF(form) (T_LIST | (form) << 24)
static inline size_t v2_width(int form) { return !form ? sizeof(V) : form == T_BOOL ? sizeof(_Bool) : sizeof(double); }

typedef struct DEnt {
    Str *k; /* NULL: a removed entry's hole */
    V v;
} DEnt;

typedef struct DIdx {
    int32_t slot;  /* its number + 1; 0 empty, -1 deleted */
    uint32_t hash; /* of its key: looked at before the key, and all a bigger index needs */
} DIdx;

/* The index of a dict of more than 8 slots: open addressing. */
typedef struct Index {
    size_t cap;  /* a power of two */
    size_t tomb; /* how many are -1: they count toward its load */
    DIdx at[];
} Index;

typedef struct Dict {
    Obj h;
    uint32_t n;    /* entries */
    uint32_t used; /* slots, holes included */
    uint32_t cap;
    uint8_t named; /* a key of it may be, or have been, a dict method's name */
    uint8_t own;   /* its entries are behind it, in its block */
    DEnt *e;
    Index *idx;
} Dict;

/* Blocks of fewer than SMALL times 16 bytes come from lists of freed ones (value.c). The few items a list is made
 * with, and a dict's entries, are behind it in its block, until it grows. An empty list's place for them is inside its
 * block too, so no array of its own is there. */
#define SMALL 19
#define FEW_ITEMS ((SMALL * 16 - 16 - sizeof(List)) / sizeof(V))
#define FEW_ENTRIES ((SMALL * 16 - 16 - sizeof(Dict)) / sizeof(DEnt))
#define OWN_BYTES (FEW_ITEMS * sizeof(V))
#define OWN_ITEMS(l) ((V *)((l) + 1))
#define OWN_ENTRIES(d) ((DEnt *)((d) + 1))
/* Item i of the list o, an `Obj *`, when it was made with n items at most and its length never changes; the value of
 * entry i of the dict o, when it was made with that one, has n at most and never loses one (INTERNALS 23.2). */
#define V2_ITEM(o, n, i) (&((n) <= FEW_ITEMS ? OWN_ITEMS((List *)(o)) : ((List *)(o))->items)[i])
#define V2_NUM(T, o, n, i) ((V *)&((T *)((n) * sizeof(T) <= OWN_BYTES ? OWN_ITEMS((List *)(o)) : V2_NUMS((List *)(o))))[i])
#define V2_FIELD(o, n, i) (&((n) <= FEW_ENTRIES ? OWN_ENTRIES((Dict *)(o)) : ((Dict *)(o))->e)[i].v)

typedef struct Layout {
    int n;
    Str *const *names;
    const uint8_t *kept; /* which slots a function made in the scope uses (5.6) */
    int module;          /* a file's top level: the file's index; else -1 */
} Layout;

typedef struct Frame {
    Obj h;
    const Layout *l;
    struct Frame *parent;
    V s[];
} Frame;
#define FRAME_SIZE(n) (sizeof(Frame) + (size_t)(n) * sizeof(V))

typedef struct Param {
    Str *name;
    V def;
    uint8_t has_def, rest;
} Param;

typedef int (*BuiltinFn)(V *a, int site, V *out);
typedef struct Builtin {
    Str *name;
    int np;
    const Param *p;
    BuiltinFn f;
    int rest; /* one of them is a `...rest` */
} Builtin;

typedef struct V2Fn {
    Str *name; /* `greet`, or `func@main.v2:12` */
    int np;
    Str *const *pnames;
    const uint8_t *hasdef; /* 2: a literal, which dflt makes without a frame */
    Str *rest_name; /* NULL: none */
    const Layout *layout; /* the parameters first, then the rest one */
    int (*body)(Frame *f, V *ret);
    int (*dflt)(int i, Frame *f, V *out);
    /* a function no closure can see into (23.2): its locals are C variables, and a call with
     * exactly its positional arguments makes no frame: env the closure's, a the arguments, which it
     * may assign to but are the caller's to let go of; else NULL */
    int (*direct)(Frame *env, V *a, V *ret);
    int keeps; /* it assigns to none of its parameters */
} V2Fn;

typedef struct Func {
    Obj h;
    const V2Fn *fn; /* a closure's, else NULL */
    Frame *env;
    const Builtin *bi; /* a builtin's, else NULL */
} Func;

/* A handle (an object of a block's language, 11.2) or a function of a block: the runtime's id
 * for it, and what messages say of it (11.6). */
typedef struct Foreign {
    Obj h;
    uint64_t id;
    uint8_t func; /* type() is func, else handle */
    uint8_t callable;
    uint8_t native; /* a native pointer (16.6) */
    Str *tag, *type; /* a handle's language and its type there */
    Str *plain;      /* for one to_data can't make data of (a date), the block that can (11.5), or NULL */
} Foreign;

/* A native pointer (16.6): it goes only to extern functions, and its messages say so. */
#define V2_NATIVE_PTR(v) (V2_HANDLE(v) && ((Foreign *)(v).o)->native)
const char *v2_native_ops(V v);

typedef struct TraceEnt {
    Str *name; /* NULL: the top level */
    int site;
} TraceEnt;

/* What an error that came from the runtime has in place of a site and its calls (23.6). */
typedef struct ErrX {
    Str *file; /* its place: the file as shown, or NULL when it has none */
    int line, col, pad;
    Str *text;                /* the place's line and its caret's columns, as Site's */
    Str *lang, *foreign_type; /* NULL: none */
    int nframes;              /* its frames as texts, innermost first; -1: no trace */
    Str **frames;
    uint64_t id; /* the runtime's own error: it goes back as itself */
} ErrX;

typedef struct Err {
    Obj h;
    Str *kind, *msg;
    V data, cause;
    Str *hint, *detail;
    int site; /* -1 until raised */
    int ntrace;
    TraceEnt *trace;
    ErrX *x; /* NULL for an error made here */
} Err;

typedef int (*MethodFn)(V *self, V *a, int site, V *out);
typedef struct Method {
    Str *name;
    int np;
    const Param *p;
    MethodFn f;
    int rest;
} Method;

typedef struct MTable {
    int n;
    const Method *m;
} MTable;

/* The program's tables, written by the compiler. */
typedef struct Site {
    int file, line, col;
    int pad;          /* the caret's columns */
    const char *text; /* the source line, as an uncaught error shows it above its caret (2.4) */
    int ha, hb;       /* an op='s or a unary minus's: the hints for a null on its left and right, from 1 (0: none) */
} Site;

typedef struct Top {
    Str *name;
    int line;
    const char *how; /* let, const, func, import */
} Top;

typedef struct FileInfo {
    Str *display;
    Str *dir; /* script_dir() of code in it */
    int ntop;
    const Top *top;
} FileInfo;

typedef struct NameSite {
    Str *name;
    int site;
    const char *inside; /* the NameError for a name declared in a nested body (5.9), or NULL */
    const char *habit;  /* Python's or JavaScript's name for what V2 spells otherwise, or NULL */
#ifdef V2_CARRIED
    const char *import; /* a block of the file defines the name, or has it as its label (5.9), or NULL */
#endif
} NameSite;

typedef struct ModuleDef {
    int (*run)(V *ns); /* the file's top level; ns: its namespace, or NULL for the entry */
    Str *shown;        /* the path a circular import's message shows */
    int failed;        /* run only makes the error: the file didn't parse (6.4) */
} ModuleDef;

typedef struct Program {
    int nstrs;
    Str *strs;
    int nfiles;
    const FileInfo *files;
    const Site *sites;
    const NameSite *names;
    const char *const *hints; /* where a null came from (5.3), by index */
    int nbuiltins;
    const Builtin *builtins;
    const Layout *builtin_layout;
    MTable methods[T_DICT - T_STR + 1]; /* by kind, from T_STR on; T_FOREIGN has none */
    int nmodules;
    const ModuleDef *modules; /* 0 is the entry */
    int max_calls;            /* the recursion limit (5.9) */
} Program;

/* -- the runtime's state ------------------------------------------------------------------------ */

extern const Program *v2_prog;
/* The methods of o's kind, NULL when it has none. */
static inline const MTable *v2_methods_of(V o) {
    unsigned k = (unsigned)o.t - T_STR;
    return k <= T_DICT - T_STR && v2_prog->methods[k].n ? &v2_prog->methods[k] : NULL;
}
extern Err *v2_err;       /* the error being raised */
extern size_t v2_held;    /* the bytes of memory the values have (value.c) */
extern Frame *v2_builtins; /* the builtins' frame, the root of every chain */

/* -- memory ------------------------------------------------------------------------------------ */

void v2_free(Obj *o);
void *v2_obj_new(size_t size, int kind);
extern Obj *v2_freed[SMALL]; /* the freed blocks of each size in 16 bytes, linked by their first words */
void *v2_new_block(size_t c); /* a block of that size */
/* v2_obj_new for a size under SMALL * 16 that the compiler knows. */
static inline __attribute__((always_inline)) void *v2_few(size_t size, int kind) {
    size_t c = (size + 15) / 16;
    Obj *o = v2_freed[c];
    if (__builtin_expect(o != NULL, 1)) v2_freed[c] = *(Obj **)o;
    else o = v2_new_block(c);
    o->rc = 1;
    o->head = V2_HEAD(kind, c);
    return o;
}
List *v2_list_new(size_t cap);
List *v2_list_like(const List *l, size_t cap); /* of l's form */
Dict *v2_dict_sized(size_t cap); /* with room for so many keys */
/* The same for up to FEW_ITEMS and FEW_ENTRIES. */
static inline __attribute__((always_inline)) List *v2_list_few(size_t cap) {
    List *l = v2_few(sizeof(List) + cap * sizeof(V), T_LIST);
    l->len = 0;
    l->cap = cap;
    l->items = OWN_ITEMS(l);
    return l;
}
static inline __attribute__((always_inline)) Dict *v2_dict_few(size_t cap) {
    Dict *d = v2_few(sizeof(Dict) + cap * sizeof(DEnt), T_DICT);
    d->n = d->used = 0;
    d->cap = (uint32_t)cap;
    d->named = 0;
    d->own = 1;
    d->e = OWN_ENTRIES(d);
    d->idx = NULL;
    return d;
}
/* The same for a literal's items, as many as the compiler knows. */
static inline __attribute__((always_inline)) List *v2_list_of(size_t n) { return n <= FEW_ITEMS ? v2_list_few(n) : v2_list_new(n); }
List *v2_nums_new(int form, size_t cap);
static inline __attribute__((always_inline)) List *v2_nums_of(int form, size_t n) {
    if (n * v2_width(form) > OWN_BYTES) return v2_nums_new(form, n);
    List *l = v2_few(sizeof(List) + n * v2_width(form), V2_LIST_OF(form));
    l->len = 0;
    l->cap = n;
    l->items = V2_HIDE(OWN_ITEMS(l));
    return l;
}
static inline __attribute__((always_inline)) Dict *v2_dict_of(size_t n) { return n <= FEW_ENTRIES ? v2_dict_few(n) : v2_dict_sized(n); }
void v2_obj_free(Obj *o); /* its memory only */
void *v2_arr(size_t bytes);
void v2_arr_free(void *p, size_t bytes);
void v2_items_free(List *l); /* its array */
void v2_like(const Obj *k, V *to);
void v2_let_go_plain(Obj *o); /* value.c, for gc.c */
void *v2_alloc(size_t n);
void *v2_realloc(void *p, size_t n);
void v2_look_later(void);
/* Objects, one after another. */
typedef struct Objs {
    Obj **p;
    size_t n, cap;
} Objs;
static inline void v2_objs_push(Objs *s, Obj *o) {
    if (s->n == s->cap) s->p = v2_realloc(s->p, (s->cap = s->cap ? s->cap * 2 : 16) * sizeof(Obj *));
    s->p[s->n++] = o;
}
/* What can hold another: a list, a dict, a function, a frame or an error. */
static inline int v2_container(const Obj *o) { return o->kind >= T_LIST && o->rc < V2_IMMORTAL; }

static inline void v2_inc(V v) {
    if (V2_ISOBJ(v.t)) v.o->rc++;
}
/* gc.c: a cycle may go through o. Called for a list or dict before a container is stored in it that it
 * wasn't made with (v2_stored), and for the scope a function is made in: nothing else closes one. */
void v2_mark(Obj *o);
static inline void v2_stored(Obj *o, int t) {
    if (t >= T_LIST && !o->gc) v2_mark(o);
}
static inline void v2_decref_obj(Obj *o) {
    if (--o->rc == 0) v2_free(o);
}
static inline void v2_dec(V v) {
    if (V2_ISOBJ(v.t)) v2_decref_obj(v.o);
}
static inline void v2_rel(V *v) {
    if (V2_ISOBJ(v->t)) v2_decref_obj(v->o);
    v->t = T_NULL;
}
/* The same (and v2_replace_flat) for what holds nothing or is a list or a dict with nothing in it to let go of, as the
 * build has proved (INTERNALS 23.2). */
void v2_free_flat(Obj *o);
static inline void v2_dec_flat(V v) {
    if (V2_ISOBJ(v.t) && --v.o->rc == 0) v2_free_flat(v.o);
}
static inline void v2_rel_flat(V *v) {
    v2_dec_flat(*v);
    v->t = T_NULL;
}

#define V2_NULLV ((V){.t = T_NULL})
static inline V v2_int(int64_t i) {
    V v = {.t = T_INT};
    v.i = i;
    return v;
}
static inline V v2_float(double f) {
    V v = {.t = T_FLOAT};
    v.f = f;
    return v;
}
static inline V v2_bool(int b) {
    V v = {.t = T_BOOL};
    v.i = b != 0;
    return v;
}
static inline V v2_obj(int t, void *o) {
    V v = {.t = (uint8_t)t};
    v.o = (Obj *)o;
    return v;
}
/* `*d = v` in two words, konst cleared. A plain copy goes through a vector register, and right after
 * its two halves were written (V2_SET, a result built in place) it waits for both stores. */
static inline void v2_put(V *d, V v) {
    d->w = v.t;
    d->i = v.i;
}

/* Generated code writes a value's fields, never a struct returned by value: GCC at -O2 gives
 * each such site a stack slot of its own, and a call of 2,500 arguments took 40 KB a call. */
#define V2_SET(d, tag, field, val) ((d).w = (uint8_t)(tag), (d).field = (val))
#define V2_LIT(d, tag, obj) V2_SET(d, tag, o, &(obj)->h)
/* Entry k of a dict that a literal makes, e its entries (`p[i]` in generated code). */
#define V2_ENT(e, k) (((DEnt *)(e))[k])
static inline double v2_dbits(uint64_t b) {
    double f;
    memcpy(&f, &b, 8);
    return f;
}

/* (`small`: nothing frees it, and its `at` is free for its hash.) */
#define V2_STR_LIT(text) \
    { {V2_IMMORTAL, T_STR, 0, 1, 0}, sizeof(text) - 1, 0, -1, (char *)(text) }

/* -- values (value.c) -------------------------------------------------------------------------- */

Str *v2_str_new(const char *p, size_t n);
Str *v2_str_alloc(size_t n); /* n bytes to fill, NUL after them */
Str *v2_str_vfmt(const char *fmt, va_list ap);
Str *v2_str_char(const char *p, size_t n); /* the text of one character, of n bytes */
Str *v2_str_int(int64_t i);
Str *v2_key(const char *p, size_t n); /* a key of data, which other dicts may have too: made once */
/* A piece of an f-string. */
typedef struct {
    const char *p;
    size_t n;
} Piece;
#define V2_PIECE(v) {((Str *)(v)->o)->p, ((Str *)(v)->o)->len}
Str *v2_join(const Piece *g, int k);
Bytes *v2_bytes_alloc(size_t n);
void v2_str_append(V *slot, const char *p, size_t n); /* in place when nothing else holds it */
size_t v2_str_byte(Str *s, int64_t ch); /* the byte offset of character ch */
Str *v2_str_cstr(const char *p);
int64_t v2_str_chars(Str *s);
static inline int64_t v2_chars(Str *s) { return s->chars >= 0 ? s->chars : v2_str_chars(s); }
static inline uint64_t v2_word(const char *p) {
    uint64_t w;
    memcpy(&w, p, 8);
    return w;
}
static inline uint64_t v2_half(const char *p) {
    uint32_t w;
    memcpy(&w, p, 4);
    return w;
}
/* n bytes, most often few: a call of memcpy is most of what copying a short text costs. The bits that any of them has, or
 * all bits where they are more than 32: what v2_counted takes. */
static inline uint64_t v2_bytes(char *to, const char *from, size_t n) {
#define V2_ENDS(T) ({ T x, y; memcpy(&x, from, sizeof x); memcpy(&y, from + n - sizeof y, sizeof y); memcpy(to, &x, sizeof x); memcpy(to + n - sizeof y, &y, sizeof y); x | y; })
    if (n > 32) {
        memcpy(to, from, n);
        return UINT64_MAX;
    }
    if (n > 16) {
        unsigned __int128 all = V2_ENDS(unsigned __int128);
        return (uint64_t)(all | all >> 64);
    }
    if (n >= 8) return V2_ENDS(uint64_t);
    if (n >= 4) return V2_ENDS(uint32_t);
    if (!n) return 0;
    unsigned char a = from[0], b = from[n / 2], c = from[n - 1];
    to[0] = a, to[n / 2] = b, to[n - 1] = c;
    return a | b | c;
#undef V2_ENDS
}
#define V2_HIGH 0x8080808080808080u /* the bit of each byte that no ASCII character has */
/* The `chars` of a text of n bytes that have these bits: all are ASCII, or they aren't counted yet. */
static inline int64_t v2_counted(uint64_t bits, size_t n) { return bits & V2_HIGH ? -1 : (int64_t)n; }
/* The texts of one ASCII character are the same objects everywhere, each made at the first of it. */
typedef struct {
    Str s;
    char p[16];
} Char1;
extern Char1 v2_char1[128];
/* The character that is c, one of ASCII, or NULL when it isn't made yet. */
static inline Str *v2_ascii(unsigned char c) { return v2_char1[c].s.p ? &v2_char1[c].s : NULL; }
Str *v2_char_far(Str *s, int64_t i);
/* s[i], NULL when there is no such character. */
static inline Str *v2_char_of(Str *s, int64_t i) {
    Str *c;
    if (s->chars == (int64_t)s->len && (uint64_t)i < s->len && (c = v2_ascii((unsigned char)s->p[i]))) return c;
    return v2_char_far(s, i);
}
void v2_str_grow(V *x, Str *r);
/* x += r, both texts (5.1). */
static inline void v2_str_add(V *x, Str *r) {
    Str *s = (Str *)x->o;
    size_t n = r->len, end = s->len + n;
    if (s->h.rc != 1 || end >= s->cap || n > 32) {
        v2_str_grow(x, r);
        return;
    }
    if (s->chars >= 0) s->chars += v2_chars(r);
    v2_bytes(s->p + s->len, r->p, n);
    s->p[end] = 0;
    s->len = end;
    if (s->h.small) s->h.at = 0; /* (its hash) */
}
static inline V v2_str(Str *s) { return v2_obj(T_STR, s); }
Bytes *v2_bytes_new(const uint8_t *p, size_t n);
List *v2_list_from(const V *x, size_t n); /* a new one of these */
List *v2_list_part(const List *l, size_t at, size_t n); /* n items of l, from at on; of its form */
List *v2_list_values(const List *l); /* all of them, as `V`s */
void v2_pack(V *v, int form); /* v, if it is a list of `V`s that a call has just made, gets that form */
/* Item i, whatever form the list has, not counted; and v there, which it doesn't look at. (By fields: `v2_put`.) */
static inline __attribute__((always_inline)) V v2_it_as(int form, const List *l, size_t i) {
    V v = {.w = form ? form : l->items[i].t};
    if (form == T_BOOL) v.i = ((const _Bool *)V2_NUMS(l))[i];
    else memcpy(&v.i, form ? (const char *)V2_NUMS(l) + i * 8 : (const char *)&l->items[i].i, 8);
    return v;
}
static inline V v2_it(const List *l, size_t i) { return v2_it_as(l->h.form, l, i); }
/* f(form, ...), always inline, with l's form a constant: a loop for each form, in which nothing asks for it. */
#define V2_BY_FORM(l, f, ...) \
    (!(l)->h.form ? f(0, __VA_ARGS__) : (l)->h.form == T_INT ? f(T_INT, __VA_ARGS__) : (l)->h.form == T_FLOAT ? f(T_FLOAT, __VA_ARGS__) : f(T_BOOL, __VA_ARGS__))
static inline __attribute__((always_inline)) void v2_put_as(int form, List *l, size_t i, V v) {
#ifdef V2_DEBUG
    if (form) v2_fits(form, v.t);
#endif
    if (!form) v2_put(&l->items[i], v);
    else if (form == T_BOOL) ((_Bool *)V2_NUMS(l))[i] = v.i != 0;
    else memcpy((char *)V2_NUMS(l) + i * 8, &v.i, 8);
}
static inline void v2_put_it(List *l, size_t i, V v) { v2_put_as(l->h.form, l, i, v); }
void v2_copy_values(V *to, const V *from, size_t n); /* each counted once more */
List *v2_list_try(int form, size_t cap); /* NULL when memory has no room */
Str *v2_str_try(size_t n);
void v2_list_push(List *l, V v); /* takes v */
void v2_list_add(List *l, V v);  /* the same while l is being made (v2_dict_put) */
void v2_list_more(List *l, V v); /* v2_list_push of a list of any form: the other two are for `V`s */
void v2_copy_nums(void *to, const void *from, size_t n, size_t width);
void v2_list_grow(List *l);
/* The place of a new last item, to be written at once (v2_stored is the caller's). */
static inline V *v2_room(List *l) {
    if (l->len == l->cap) v2_list_grow(l);
    return &l->items[l->len++];
}
static inline void *v2_num_room(List *l, size_t width) {
    if (l->len == l->cap) v2_list_grow(l);
    return (char *)V2_NUMS(l) + l->len++ * width;
}
/* Whether n bytes are the same at a and b. libc's memcmp reads 32 at once also for a short text: into
 * the next block, which stalls when that was written just before. */
static inline int v2_same(const char *a, const char *b, size_t n) {
#define V2_WORD(T, i) ({ T x, y; memcpy(&x, a + (i), sizeof x); memcpy(&y, b + (i), sizeof y); x ^ y; })
    if (n > 16) return memcmp(a, b, n) == 0;
    if (n >= 8) return (V2_WORD(uint64_t, 0) | V2_WORD(uint64_t, n - 8)) == 0;
    if (n >= 4) return (V2_WORD(uint32_t, 0) | V2_WORD(uint32_t, n - 4)) == 0;
    return n == 0 || ((a[0] ^ b[0]) | (a[n / 2] ^ b[n / 2]) | (a[n - 1] ^ b[n - 1])) == 0;
#undef V2_WORD
}
Dict *v2_dict_copy(Dict *d);
static inline Dict *v2_dict_new(void) { return v2_dict_sized(0); }
V *v2_dict_get(Dict *d, Str *k);
void v2_dict_set(Dict *d, Str *k, V v); /* takes k's reference and v */
/* The same while d is being made and nothing else can reach it, so that it closes no cycle: of any
 * key, and of one that d doesn't have. */
void v2_dict_put(Dict *d, Str *k, V v);
void v2_dict_add(Dict *d, Str *k, V v);
int v2_dict_remove(Dict *d, Str *k, V *out);

const char *v2_type_name(V v);
const char *v2_a_type_name(V v);
int v2_truthy(V v); /* borrows */
int64_t v2_typed_room(int64_t bound);
static inline int v2_yes(const V *v) { return v->t == T_BOOL ? (int)v->i : v2_truthy(*v); }
static inline int v2_truth(V *v) {
    int b = v2_yes(v);
    v2_rel(v);
    return b;
}

/* A growing text buffer. */
typedef struct Buf {
    char *p;
    size_t len, cap;
} Buf;
void v2_buf_room(Buf *b, size_t n);
void v2_buf_add(Buf *b, const char *p, size_t n);
void v2_buf_int(Buf *b, int64_t i);
size_t v2_int_text(char *to, int64_t i); /* `to`: 24 bytes; the length, no NUL */
void v2_buf_str(Buf *b, const char *s);
void v2_buf_fmt(Buf *b, const char *fmt, ...);
Str *v2_buf_take(Buf *b); /* its text, or its bytes; the buffer is empty again */
Bytes *v2_buf_bytes(Buf *b);

/* The character of s (UTF-8, n bytes) at *i, and *i past it. */
static inline uint32_t v2_utf8_next(const char *s, size_t n, size_t *i) {
    unsigned char c = (unsigned char)s[*i];
    uint32_t cp;
    int extra;
    if (c < 0x80) { (*i)++; return c; }
    if ((c & 0xE0) == 0xC0) { cp = c & 0x1F; extra = 1; }
    else if ((c & 0xF0) == 0xE0) { cp = c & 0x0F; extra = 2; }
    else { cp = c & 0x07; extra = 3; }
    (*i)++;
    while (extra-- && *i < n) cp = (cp << 6) | ((unsigned char)s[(*i)++] & 0x3F);
    return cp;
}

void v2_utf8_put(Buf *b, uint32_t c);                       /* unicode.c */
size_t v2_utf8_valid(const uint8_t *p, size_t n, int *cut); /* io.c */
int v2_is_space(uint32_t c);
int v2_is_stand_in(uint32_t c);
void v2_trim(const char **p, size_t *n); /* methods.c */
int v2_parse_f64(const char *t, size_t n, double *x); /* builtins.c */

void v2_float_text(Buf *b, double x);
void v2_finite_text(Buf *b, double x, int json);
const char *v2_strerror(int e); /* glibc's text, as V2 prints it */
void v2_quoted(Buf *b, const char *s, size_t n);
int v2_repr(Buf *b, V v, int site); /* str() of a value inside a container; borrows */
void v2_dict_setup(void);
int v2_str_of(V *v, int site, V *out);         /* str(v) */

int v2_eq(V a, V b, int *out);    /* borrows */
int v2_order(V a, V b, const char *op, int *out); /* -1, 0, 1, or 2 for unordered; borrows */
int v2_binop(int op, V *a, V *b, int site, int ha, int hb, V *out);
int v2_neg(V *a, int site, V *out);
int v2_same_text(V *a, V *b); /* two strings, consumed */
/* Comparisons of values where they are, both declared. Whether a and b are equal, as v2_eq has it: 1 or 0, -1
 * when that takes a look inside. */
int v2_same_at(const V *a, const V *b);
int v2_find_in(const List *l, V x, size_t *at); /* `v2_same_at` of the first item it isn't 0 for, *at; 0 when it is for all */
int v2_order_text(const Str *a, const Str *b); /* below 0, 0 or above 0 */
int v2_is_ascii(const char *s, size_t len);
static inline int v2_is_text(const V *v, const Str *s) {
    const Str *x = (const Str *)v->o;
    return v->t == T_STR && (x == s || (x->len == s->len && v2_same(x->p, s->p, s->len)));
}
/* The same for a text of one byte. A string has a NUL after its last one, so an empty one is below any. */
static inline int v2_is_byte(const V *v, int64_t c) {
    const Str *x = (const Str *)v->o;
    return v->t == T_STR && x->len == 1 && (unsigned char)x->p[0] == c;
}
/* That byte, or -1. */
static inline int v2_byte_of(const V *v) {
    const Str *x = (const Str *)v->o;
    return v->t == T_STR && x->len == 1 ? (unsigned char)x->p[0] : -1;
}
/* Whether x, the ASCII character c or the text k is in y: 1 or 0, -1 when that takes a look inside an item, or
 * it fails. */
int v2_in_at(const V *x, const V *y);
int v2_byte_in(int64_t c, const V *y);
static inline int v2_order_byte(const V *v, int c) {
    const Str *x = (const Str *)v->o;
    int d = (unsigned char)x->p[0] - c;
    return d ? d : x->len > 1;
}

enum { OP_ADD, OP_SUB, OP_MUL, OP_DIV, OP_REM, OP_POW, OP_EQ, OP_NE, OP_LT, OP_GT, OP_LE, OP_GE, OP_IN, OP_NOTIN };

/* x % y with y's sign, y not 0; then the same but for 0 and -1, which give 1 and no result. */
static inline int64_t v2_mod(int64_t x, int64_t y) {
    if (y == -1) return 0;
    int64_t m = x % y;
    return m != 0 && ((m < 0) != (y < 0)) ? m + y : m;
}
static inline int v2_irem(int64_t x, int64_t y, int64_t *r) {
    if (y == 0 || y == -1) return 1;
    *r = v2_mod(x, y);
    return 0;
}

/* Two ints, the hottest path there is; anything else goes to v2_binop. */
static inline int v2_bin(int op, V *a, V *b, int site, int ha, int hb, V *out) {
    if (a->t == T_INT && b->t == T_INT) {
        int64_t x = a->i, y = b->i, r;
        switch (op) {
        case OP_ADD:
            if (__builtin_add_overflow(x, y, &r)) break;
            V2_SET(*out, T_INT, i, r);
            return 0;
        case OP_SUB:
            if (__builtin_sub_overflow(x, y, &r)) break;
            V2_SET(*out, T_INT, i, r);
            return 0;
        case OP_MUL:
            if (__builtin_mul_overflow(x, y, &r)) break;
            V2_SET(*out, T_INT, i, r);
            return 0;
        case OP_LT: V2_SET(*out, T_BOOL, i, x < y); return 0;
        case OP_GT: V2_SET(*out, T_BOOL, i, x > y); return 0;
        case OP_LE: V2_SET(*out, T_BOOL, i, x <= y); return 0;
        case OP_GE: V2_SET(*out, T_BOOL, i, x >= y); return 0;
        case OP_EQ: V2_SET(*out, T_BOOL, i, x == y); return 0;
        case OP_NE: V2_SET(*out, T_BOOL, i, x != y); return 0;
        case OP_REM:
            if (v2_irem(x, y, &r)) break;
            V2_SET(*out, T_INT, i, r);
            return 0;
        default: break;
        }
    }
    /* Floats, or an int and a float, as ops.c's num() takes them: + - * on doubles; two floats
     * compared as C compares them, which is V2's order (NaN unordered: every comparison false but
     * !=). */
    int af = a->t == T_FLOAT, bf = b->t == T_FLOAT;
    if ((af || a->t == T_INT) && (bf || b->t == T_INT) && (af || bf)) {
        double x = af ? a->f : (double)a->i, y = bf ? b->f : (double)b->i;
        switch (op) {
        case OP_ADD: V2_SET(*out, T_FLOAT, f, x + y); return 0;
        case OP_SUB: V2_SET(*out, T_FLOAT, f, x - y); return 0;
        case OP_MUL: V2_SET(*out, T_FLOAT, f, x * y); return 0;
        default: break;
        }
        if (af && bf) {
            switch (op) {
            case OP_LT: V2_SET(*out, T_BOOL, i, x < y); return 0;
            case OP_GT: V2_SET(*out, T_BOOL, i, x > y); return 0;
            case OP_LE: V2_SET(*out, T_BOOL, i, x <= y); return 0;
            case OP_GE: V2_SET(*out, T_BOOL, i, x >= y); return 0;
            case OP_EQ: V2_SET(*out, T_BOOL, i, x == y); return 0;
            case OP_NE: V2_SET(*out, T_BOOL, i, x != y); return 0;
            default: break;
            }
        }
    }
    if ((op == OP_EQ || op == OP_NE) && a->t == T_STR && b->t == T_STR) {
        int same = v2_same_text(a, b);
        V2_SET(*out, T_BOOL, i, same == (op == OP_EQ));
        return 0;
    }
    return v2_binop(op, a, b, site, ha, hb, out);
}
/* Numbers of one kind for sure (23.2) have their operators in the generated code. Why one of these has no
 * result: always 1. */
#define V2_COLD __attribute__((cold))
V2_COLD int v2_overflow(int op, int site);
V2_COLD int v2_by_zero(int site);
/* An int and a float, exactly (5.2): whether they are equal; -1, 0, 1, or 2 when f is NaN. */
#define V2_TWO_63 9223372036854775808.0
static inline int v2_eq_if(int64_t i, double f) {
    return f == __builtin_trunc(f) && f >= -V2_TWO_63 && f < V2_TWO_63 && (int64_t)f == i;
}
static inline int v2_cmp_if(int64_t i, double f) {
    if (f != f) return 2;
    if (f >= V2_TWO_63) return -1;
    if (f < -V2_TWO_63) return 1;
    double t = __builtin_trunc(f);
    int64_t ti = (int64_t)t;
    if (i != ti) return i < ti ? -1 : 1;
    return f > t ? -1 : f < t ? 1 : 0;
}
/* div(x, y) that has a result. */
static inline int64_t v2_div(int64_t x, int64_t y) {
    int64_t q = x / y;
    return x % y != 0 && ((x < 0) != (y < 0)) ? q - 1 : q;
}
/* x % y, y not 0; x ** y, but 0.0 to a power below 0 */
__attribute__((const)) double v2_fmod(double x, double y);
__attribute__((const)) double v2_fpow(double x, double y);
/* x op= y in place when x's slot holds a number that isn't constant and old (x as read) and rhs are
 * numbers whose result needs no error: 0; else 1, nothing done. */
static inline int v2_cnum(V *s, int op, const V *old, const V *rhs) {
    if (s->konst || (s->t != T_INT && s->t != T_FLOAT)) return 1;
    int af = old->t == T_FLOAT, bf = rhs->t == T_FLOAT;
    if (!(af || old->t == T_INT) || !(bf || rhs->t == T_INT)) return 1;
    if (!af && !bf && op != OP_DIV) {
        int64_t r;
        switch (op) {
        case OP_ADD:
            if (__builtin_add_overflow(old->i, rhs->i, &r)) return 1;
            break;
        case OP_SUB:
            if (__builtin_sub_overflow(old->i, rhs->i, &r)) return 1;
            break;
        case OP_MUL:
            if (__builtin_mul_overflow(old->i, rhs->i, &r)) return 1;
            break;
        case OP_REM:
            if (v2_irem(old->i, rhs->i, &r)) return 1;
            break;
        default: return 1;
        }
        V2_SET(*s, T_INT, i, r);
        return 0;
    }
    double x = af ? old->f : (double)old->i, y = bf ? rhs->f : (double)rhs->i;
    switch (op) {
    case OP_ADD: x += y; break;
    case OP_SUB: x -= y; break;
    case OP_MUL: x *= y; break;
    case OP_DIV:
        if (y == 0.0) return 1;
        x /= y;
        break;
    default: return 1;
    }
    V2_SET(*s, T_FLOAT, f, x);
    return 0;
}

/* `x op= y` where x is, y in rhs: 0 and y consumed, or 1 and nothing done when it takes more than
 * two numbers without an error, or a string added to one. */
static inline int v2_onto(V *x, int op, V *rhs) {
    if (op != OP_ADD || x->t != T_STR || rhs->t != T_STR || x->konst) return v2_cnum(x, op, x, rhs);
    v2_str_append(x, ((Str *)rhs->o)->p, ((Str *)rhs->o)->len);
    v2_rel(rhs);
    return 0;
}

/* -- errors (error.c) -------------------------------------------------------------------------- */

int v2_fail(const char *kind, const char *fmt, ...);       /* a new error in v2_err; returns 1 */
int v2_fail_hint(const char *kind, const char *hint, const char *fmt, ...);
int v2_raise(int site);                                     /* place v2_err if it has no place; returns 1 */
int v2_fail_at(int site, const char *kind, const char *fmt, ...);
void v2_set_hint(const char *hint);                         /* v2_err's hint, unless it has one */
const char *v2_whole(V got);                                /* the hint where `got` stands for an int */
int v2_no_bound(int site, V bad);                           /* a range's bound that isn't an int */
int v2_no_int(V v, const char *f, const char *param);       /* an argument that isn't one */
Err *v2_error_new(Str *kind, Str *msg, V data);             /* takes all three */
int v2_throw(V *v, int site);
int v2_error_field(Err *e, Str *name, V *out);
const char *v2_did_you_mean(const char *name, const char *const *cands, int n);
/* the same with lengths (text may hold NUL): the index of the closest, or -1 */
int v2_did_you_mean_n(const char *name, size_t nlen, const char *const *cands, const size_t *lens, int count);
int v2_fail_str(const char *kind, Str *msg); /* takes msg */
void v2_report(Err *e);                                     /* an uncaught error, to stderr */

/* -- frames (frame.c) -------------------------------------------------------------------------- */

#ifdef V2_DEBUG
void v2_ended(Frame **F, int nf, V *t, int nt, V *L, int nl); /* aborts if one of them holds something */
/* Aborts unless what the build proved of a value holds: its kind and its items' are among these, a bit
 * each (`1 << T_...`). `at`: the program's line. */
void v2_sure(const V *v, unsigned kinds, unsigned items, const char *at);
/* The same of a list's length, from least to most and never another; of a dict's entry `least`, always `key`'s. */
void v2_fixed(const V *v, size_t least, size_t most, const Str *key, const char *at);
void v2_has_object(const Obj *o, const V *v); /* aborts unless o, a name's variable for its object, is v's */
/* Let go of the count of a value that was only lent, which only a debug build has: they abort if it is the last. */
void v2_dec_lent(V v);
void v2_rel_lent(V *v);
/* The konst of a name's slot that has such a count: what looks there by name finds null, as in any other build. */
#define V2_LENT 2
#endif
Frame *v2_frame(const Layout *l, Frame *parent); /* holds parent */
void v2_leave(Frame *f);                         /* a scope ends: its frame, trimmed if held (5.6) */
/* *s into *out, which holds nothing. (Field by field: a value copied whole goes through a vector
 * register, and reading its tag back then stalls on store forwarding.) */
static inline void v2_copy(const V *s, V *out) {
    uint8_t t = s->t;
    Obj *o = s->o;
    out->w = t;
    out->o = o;
    if (V2_ISOBJ(t)) o->rc++;
}
/* A slot of a scope whose slots are C variables (23.2) or of a frame, read and written in place:
 * 1 when it goes by name instead (empty: not declared yet; a write to a constant), nothing done. */
static inline int v2_rget(const V *s, V *out) {
    if (s->t == T_EMPTY) return 1;
    v2_copy(s, out);
    return 0;
}
static inline int v2_rset(V *s, V *v) {
    uint8_t ot = s->t;
    if (ot == T_EMPTY || s->konst) return 1;
    Obj *oo = s->o;
    s->w = v->t;
    s->i = v->i;
    v->t = T_NULL;
    if (V2_ISOBJ(ot)) v2_decref_obj(oo);
    return 0;
}
static inline void v2_decl(V *s, V *v, int konst) {
    uint8_t ot = s->t;
    Obj *oo = s->o;
    s->w = v->t | (uint64_t)(uint8_t)konst << 8;
    s->i = v->i;
    v->t = T_NULL;
    if (V2_ISOBJ(ot)) v2_decref_obj(oo);
}
/* The scopes whose slots are C variables open at a by-name site, outermost first: each a layout
 * and where its slots start in the function's array L; the first `args` of the first scope are the
 * function's arguments, in a. */
typedef struct RegScopes {
    int n;
    const Layout *const *l;
    const int *base;
    int args;
} RegScopes;
/* x op= y on a slot: 0 done, 1 an error, 2 the result in *rhs to be stored by name (the slot is
 * empty, or a constant). */
int v2_compound_slot(V *s, int op, int opsite, V *old, V *rhs);
/* 5.6's by-name paths from env with the scopes of C variables rs open (NULL: none), on frames
 * made of them (access.c), as one call where the generated code needs one. */
int v2_lookup_r(Frame *env, const RegScopes *rs, V *L, V *a, int name, V *out);
int v2_assign_name_r(Frame *env, const RegScopes *rs, V *L, V *a, V *v, int name);
int v2_get_old_r(Frame *env, const RegScopes *rs, V *L, V *a, int name, V *out); /* x op= y: x read before y, NameError as for an assignment */
int v2_compound_store_r(Frame *env, const RegScopes *rs, V *L, V *a, int op, int opsite, int name, V *old, V *rhs);
/* x op= y on slot s (v2_compound_slot), stored by name when it must be */
int v2_compound_r(Frame *env, const RegScopes *rs, V *L, V *a, V *s, int op, int opsite, int name, V *old, V *rhs);
V *v2_slot_named(Frame *f, const char *name, size_t n);
V *v2_find(Frame **f, const char *name, size_t n);
int v2_lookup(Frame *env, int name, int assigning, V *out); /* by name, from env; NameError when undeclared */
int v2_assign_name(Frame *env, V *v, int name);  /* a write by name */
int v2_not_declared(Frame *env, int name, int assigning);
/* -- calls (call.c) ---------------------------------------------------------------------------- */

typedef struct CallRec {
    Str *name; /* NULL: a module's top level */
    int site;
} CallRec;
extern CallRec *v2_calls;
extern int v2_ncalls;
extern int v2_calls_max; /* how many v2_calls has room for, at most 5.9's limit */
extern uintptr_t v2_stack_low; /* the stack guard (5.9): the lowest address a call may start at, 0 for none */
#define V2_STACK_LOW ((uintptr_t)__builtin_frame_address(0) < v2_stack_low)
extern size_t v2_stack_size; /* what the calls may use seven eighths of */
size_t v2_stack_for(int max_calls);

V v2_closure(const V2Fn *fn, Frame *env);
void v2_hoist(Frame *env, V *slot, const V2Fn *fn);
int v2m_list_push(V *self, V *a, int site, V *out); /* v2_call_method knows it by its function */
int v2m_list_copy(V *self, V *a, int site, V *out);
int v2m_dict_copy(V *self, V *a, int site, V *out);
/* callee, then n positional arguments after it in memory, then nn named ones named by `names`:
 * all consumed; the result in *out (which may be the callee, but none of the arguments). */
int v2_call(V *callee, int n, int nn, Str *const *names, int site, V *out);
int v2_call_builtin(int k, V *args, int n, int site, V *out);
int v2_call_lists(V *callee, V *args, V *named, Str *const *names, int site, V *out); /* args: a list; named: a list of the values names names */
int v2_spread(V *list, V *x, int site);                              /* `...x` onto an argument list */
int v2_hidden_builtin(V *f, int name, int site);
int v2_comma_candidate(V f, int nargs);
int v2_import(int k, int site, V *out);          /* import "x.v2" as m (6.4) */
V v2_namespace(Frame *f);                        /* a module's names, those not starting with _ */
void v2_set_error(Err *e);                       /* takes e as the error being raised */
void v2_comma_hint(int h);
int v2_enter(Str *name, int site);
static inline int v2_enter_in(Str *name, int site) {
    if (v2_ncalls >= v2_calls_max || V2_STACK_LOW) return v2_enter(name, site);
    CallRec *c = &v2_calls[v2_ncalls++];
    c->name = name; /* (field by field: a struct's padding would be written too) */
    c->site = site;
    return 0;
}
static inline int v2_left(int r) {
    v2_ncalls--;
    return r;
}
/* A call, entered already, of a function with a frame: exactly its positional arguments, consumed. */
int v2_framed(const V2Fn *fn, Frame *env, V *a, V *out);
#ifdef V2_DEBUG
void v2_known(const V *f, const V2Fn *fn, const Frame *env); /* aborts unless f is fn, made in env */
void v2_lent(const V *a, const V *from); /* aborts unless both are the same value */
#endif

/* r.name(args): the callee resolved first (5.7): a function under a dict key into *f, else the
 * method into *m. Borrows o. */
int v2_method_target(V *o, Str *name, int site, int input_hint, V *f, const Method **m);
/* o, f, then the arguments after f in memory; all consumed */
int v2_call_method(V *o, V *f, const Method *m, int n, int nn, Str *const *names, int site, V *out);
int v2_call_method_lists(V *o, V *f, const Method *m, V *args, V *named, Str *const *names, int site, V *out);

/* -- members, indexing (access.c) --------------------------------------------------------------- */

int v2_member(V *o, Str *name, int site, V *out);
int v2_set_member(V *o, Str *name, V *v, int site);
int v2_index_slow(V *o, V *k, int site, int nh, int flags, V *out); /* flags: 1 the list hint, 2 o is args() */
/* `xs[i]` in range and `d[k]` present, the commonest reads; the rest, and every error, is
 * v2_index_slow's. o and k are consumed; out may be o's slot. (Field by field, as v2_rget; forced
 * inline, as GCC at -O2 leaves it a call.) */
static inline __attribute__((always_inline)) int v2_index(V *o, V *k, int site, int nh, int flags, V *out) {
    V *at = NULL;
    if (o->t == T_LIST && k->t == T_INT) {
        List *l = (List *)o->o;
        int64_t i = k->i < 0 ? k->i + (int64_t)l->len : k->i;
        if ((uint64_t)i < l->len && !l->h.form) at = &l->items[i];
    } else if (o->t == T_DICT && k->t == T_STR) {
        at = v2_dict_get((Dict *)o->o, (Str *)k->o);
    }
    if (!at) return v2_index_slow(o, k, site, nh, flags, out);
    uint8_t t = at->t;
    int64_t p = at->i;
    if (V2_ISOBJ(t)) at->o->rc++;
    v2_rel(k);
    v2_rel(o);
    out->w = t;
    out->i = p;
    return 0;
}
/* `x[i]`, `x[k]` and `d.name` of what a slot holds, read where it is: 1 and the value (a new reference)
 * for a list's item, a string's character or a dict's entry, else 0 with nothing done, and the
 * general code runs, with its errors. */
static inline int v2_at(const V *o, int64_t i, V *out) {
    if (o->t != T_LIST) {
        Str *c = o->t == T_STR ? v2_char_of((Str *)o->o, i) : NULL;
        if (c) V2_SET(*out, T_STR, o, &c->h);
        return c != NULL;
    }
    List *l = (List *)o->o;
    if (i < 0) i += (int64_t)l->len;
    if ((uint64_t)i >= l->len) return 0;
    if (l->h.form) {
        V x = v2_it(l, (size_t)i);
        out->w = x.w;
        out->i = x.i;
        return 1;
    }
    V *at = &l->items[i];
    uint8_t t = at->t;
    int64_t p = at->i;
    if (V2_ISOBJ(t)) at->o->rc++;
    out->w = t;
    out->i = p;
    return 1;
}
/* The byte that is character i of an ASCII string, else -1. */
static inline int v2_char(const V *o, int64_t i) {
    if (o->t != T_STR) return -1;
    Str *s = (Str *)o->o;
    if (s->chars != (int64_t)s->len && v2_str_chars(s) != (int64_t)s->len) return -1;
    if (i < 0) i += (int64_t)s->len;
    return (uint64_t)i < s->len ? (unsigned char)s->p[i] : -1;
}
/* A value where it is: what `a`, `d.k` or `xs[i]` names, NULL when there is none (the general code
 * finds out why). It stays there while nothing but the reading of names, members and items runs. `at`:
 * where this place of the program found the key last, looked at first. */
V *v2_slot_slow(Dict *d, const Str *k, uint32_t *at);
static inline V *v2_slot(const V *o, const Str *k, uint32_t *at) {
    if (o->t != T_DICT) return NULL;
    Dict *d = (Dict *)o->o;
    uint32_t j = *at;
    if (j < d->used && d->e[j].k == k) return &d->e[j].v;
    return v2_slot_slow(d, k, at);
}
static inline int v2_has(const V *y, Str *k, uint32_t *at) {
    if (y->t == T_DICT) return v2_slot(y, k, at) != NULL;
    V x = {.w = T_STR, .o = &k->h};
    return v2_in_at(&x, y);
}
/* `o.push(v)`, `len(x)`, and max or min of two numbers of one kind, their result in the first one's place: 1, or 0
 * with nothing done for anything else, which v2_call_method and v2_call_builtin do. */
static inline int v2_push(V *o, V *v) {
    if (o->t != T_LIST) return 0;
    List *l = (List *)o->o;
    v2_stored(&l->h, v->t);
    if (l->len < l->cap && !l->h.form) v2_put(&l->items[l->len++], *v);
    else v2_list_more(l, *v);
    v->t = T_NULL;
    v2_rel(o);
    return 1;
}
/* v2_method_target for the usual kinds, without a look through names: a method of a string, bytes, a list or a dict
 * by its place in its kind's table (`places`: a byte each, 255 for none), and a dict's own function whose name is no
 * dict method's (`at`: where this place of the program found the key last). */
static inline int v2_target(V *o, uint64_t places, uint32_t *at, Str *name, int site, int input_hint, V *f, const Method **m) {
    unsigned k = (unsigned)o->t - T_STR;
    if (k <= T_DICT - T_STR) {
        unsigned i = places >> (8 * k) & 255;
        if (i != 255 && (o->t != T_DICT || !((Dict *)o->o)->named)) {
            *m = &v2_prog->methods[k].m[i];
            f->w = T_NULL;
            return 0;
        }
        const V *v = i == 255 && o->t == T_DICT ? v2_slot(o, name, at) : NULL;
        if (v && v->t == T_FUNC) {
            *m = NULL;
            v->o->rc++;
            f->w = T_FUNC;
            f->o = v->o;
            return 0;
        }
    }
    return v2_method_target(o, name, site, input_hint, f, m);
}
/* `d.get(k)` and `d.get(k, x)` of a dict and a string, by the dict's own method: the n arguments at a. */
static inline int v2_got(V *o, const Method *m, V *a, int n) {
    if (o->t != T_DICT || !m || a->t != T_STR) return 0;
    Str *k = (Str *)a->o;
    const V *v = v2_dict_get((Dict *)o->o, k);
    uint8_t t = T_NULL;
    int64_t p = 0;
    if (v) {
        t = v->t, p = v->i;
        if (V2_ISOBJ(t)) v->o->rc++;
    } else if (n == 2) {
        t = a[1].t, p = a[1].i;
        a[1].t = T_NULL;
    }
    v2_rel(a);
    if (n == 2) v2_rel(&a[1]);
    v2_rel(o);
    o->w = t;
    o->i = p;
    return 1;
}
/* len(x), -1 for what has none here. */
static inline int64_t v2_len(const V *x) {
    switch (x->t) {
    case T_LIST: return (int64_t)((List *)x->o)->len;
    case T_DICT: return (int64_t)((Dict *)x->o)->n;
    case T_STR: return v2_chars((Str *)x->o);
    }
    return -1;
}
static inline int v2_most(V *a, int max) {
    if (a[0].t == T_INT && a[1].t == T_INT) {
        if (max ? a[1].i > a[0].i : a[1].i < a[0].i) a[0].i = a[1].i;
    } else if (a[0].t == T_FLOAT && a[1].t == T_FLOAT) {
        if (max ? a[1].f > a[0].f : a[1].f < a[0].f) a[0].f = a[1].f;
    } else {
        return 0;
    }
    a[1].t = T_NULL;
    return 1;
}
static inline V *v2_item(const V *o, int64_t i) {
    if (o->t != T_LIST) return NULL;
    List *l = (List *)o->o;
    if (i < 0) i += (int64_t)l->len;
    return (uint64_t)i < l->len ? &l->items[i] : NULL;
}
static inline V *v2_item_by(const V *o, const V *k) {
    if (k->t == T_INT) return v2_item(o, k->i);
    uint32_t at = 0;
    return k->t == T_STR ? v2_slot(o, (Str *)k->o, &at) : NULL;
}
/* p, a place in a list or a dict: the C compiler leaves out the caller's test that there is one. */
static inline V *v2_there(V *p) {
    if (!p) __builtin_unreachable();
    return p;
}
/* The same of an object that is a list, or a dict, for sure; and why there is no such item or key (`member`: `o.k`), or
 * none to assign to: always 1. o is borrowed. */
static inline V *v2_li(const Obj *o, int64_t i) {
    const List *l = (const List *)o;
    if (i < 0) i += (int64_t)l->len;
    return (uint64_t)i < l->len ? v2_there(&l->items[i]) : NULL;
}
/* The same of a list whose length is always n. */
static inline V *v2_ln(const Obj *o, size_t n, int64_t i) {
    if (i < 0) i += (int64_t)n;
    return (uint64_t)i < n ? v2_there(V2_ITEM(o, n, i)) : NULL;
}
/* The same two of a list of numbers, of `width` bytes each: where the number is. */
static inline V *v2_num(const Obj *o, size_t width, int64_t i) {
    const List *l = (const List *)o;
    if (i < 0) i += (int64_t)l->len;
    return (uint64_t)i < l->len ? v2_there((V *)((char *)V2_NUMS(l) + (size_t)i * width)) : NULL;
}
static inline V *v2_num_ln(const Obj *o, size_t width, size_t n, int64_t i) {
    if (i < 0) i += (int64_t)n;
    char *own = (char *)(n * width <= OWN_BYTES ? OWN_ITEMS((List *)o) : V2_NUMS((List *)o));
    return (uint64_t)i < n ? v2_there((V *)(own + (size_t)i * width)) : NULL;
}
static inline V *v2_ds(const Obj *o, const Str *k, uint32_t *at) {
    Dict *d = (Dict *)o;
    uint32_t j = *at;
    return j < d->used && d->e[j].k == k ? v2_there(&d->e[j].v) : v2_slot_slow(d, k, at);
}
static inline V *v2_dt(const Obj *o, const V *k) { return v2_dict_get((Dict *)o, (Str *)k->o); }
V2_COLD int v2_no_item(const V *o, int64_t i, int site, int nh, int flags);
V2_COLD int v2_no_key(const V *o, Str *k, int site, int nh, int member);
V2_COLD int v2_no_place(const V *o, int64_t i, int site);
V2_COLD int v2_no_set(const V *o, Str *k, int site, int member);
V2_COLD int v2_no_pop(int site);
static inline int v2_isnum(const V *v) { return v->t == T_FLOAT || v->t == T_INT; }
static inline double v2_dbl(const V *v) { return v->t == T_FLOAT ? v->f : (double)v->i; }
static inline int v2_at_slot(const V *v, V *out) {
    if (!v) return 0;
    v2_copy(v, out);
    return 1;
}
static inline int v2_at_name(const V *o, const V *k, V *out) {
    if (k->t == T_INT) return v2_at(o, k->i, out);
    return v2_at_slot(v2_item_by(o, k), out);
}
/* *v (consumed) to where a value is, or under key k of the dict in o. */
static inline void v2_replace(V *at, V *v) {
    uint8_t ot = at->t;
    Obj *oo = at->o;
    at->w = v->t;
    at->i = v->i;
    v->t = T_NULL;
    if (V2_ISOBJ(ot)) v2_decref_obj(oo);
}
static inline void v2_replace_flat(V *at, V *v) {
    V old = *at;
    v2_put(at, *v);
    v->t = T_NULL;
    v2_dec_flat(old);
}
static inline void v2_put_key(V *o, Str *k, uint32_t *at, V *v) {
    V *s = v2_slot(o, k, at);
    if (s) {
        v2_stored(o->o, v->t);
        v2_replace(s, v);
    } else {
        k->h.rc++;
        v2_dict_set((Dict *)o->o, k, *v);
        v->t = T_NULL;
    }
}
/* The same by a text of the program's. */
static inline void v2_put_text(V *o, const V *k, V *v) {
    k->o->rc++;
    v2_dict_set((Dict *)o->o, (Str *)k->o, *v);
    v->t = T_NULL;
}
int v2_set_index_slow(V *o, V *k, V *v, int site);
/* `xs[i] = v` in range; the rest, and every error, is v2_set_index_slow's. All three are consumed. */
static inline __attribute__((always_inline)) int v2_set_index(V *o, V *k, V *v, int site) {
    if (o->t == T_LIST && k->t == T_INT) {
        List *l = (List *)o->o;
        int64_t i = k->i < 0 ? k->i + (int64_t)l->len : k->i;
        if ((uint64_t)i < l->len) {
            v2_stored(&l->h, v->t);
            V *at = &l->items[i];
            uint8_t ot = at->t;
            Obj *oo = at->o;
            at->w = v->t;
            at->i = v->i;
            v->t = k->t = T_NULL;
            if (V2_ISOBJ(ot)) v2_decref_obj(oo);
            v2_rel(o);
            return 0;
        }
    }
    return v2_set_index_slow(o, k, v, site);
}
int v2_slice(V *o, V *lo, V *hi, int site, V *out); /* lo, hi may be T_EMPTY for missing */
int v2_member_old(V *o, Str *name, int site, V *out);                 /* borrows o */
int v2_index_old(V *o, V *k, int site, V *out);                       /* borrows o, k */
int v2_compound_member(V *o, Str *name, int op, int site, int opsite, V *old, V *rhs);
int v2_compound_index(V *o, V *k, int op, int site, int opsite, V *old, V *rhs);

/* -- iteration -------------------------------------------------------------------------------- */

typedef struct Iter {
    int kind;
    size_t i, n;
    int64_t a, step; /* range(): the first item and the step; n is the count */
} Iter;
int v2_iter_init(V *x, Iter *it, int site, int hint, const char *pairs, const char *pairs_hint); /* x becomes the snapshot */
int v2_iter_lines(const V *x, Iter *it); /* for … in x.lines() of a text: its lines one at a time; 0 for any other x */
/* 1 while there is one: with two variables *a is the index (a dict's key) and *b the item (its value); with one, *b alone */
int v2_iter_next_slow(V *x, Iter *it, int two, V *a, V *b);
Str *v2_next_char_far(const Str *s, Iter *it);
Str *v2_next_line(const Str *s, Iter *it);
/* The next character of s, which has one more: it->i is its byte, it->n its index. */
static inline Str *v2_next_char(const Str *s, Iter *it) {
    unsigned char b = (unsigned char)s->p[it->i];
    Str *c = b < 128 ? v2_ascii(b) : NULL;
    if (!c) return v2_next_char_far(s, it);
    it->i++;
    it->n++;
    return c;
}
static inline int v2_iter_next(V *x, Iter *it, int two, V *a, V *b) {
    if (it->kind != 0) return v2_iter_next_slow(x, it, two, a, b);
    if (it->i >= it->n) return 0;
    V *at = &((List *)x->o)->items[it->i];
    b->w = at->t;
    b->i = at->i;
    at->t = T_NULL; /* the loop's own copy moves into the frame */
    if (two) V2_SET(*a, T_INT, i, (int64_t)it->i);
    it->i++;
    return 1;
}
int v2_range_bounds(V *args, int n, int64_t *start, int64_t *step, uint64_t *count);
int v2_range_ints(V *args, int n, int site, V *out); /* range() with its ints as C's; takes the arguments */
/* map() of a function that gives only what the form is for, and values() of a dict that holds nothing else. */
int v2_map_nums(V *self, V *a, int site, V *out, int form);
int v2_values_nums(V *self, V *a, int site, V *out, int form);
int v2_range_iter(V *args, int n, Iter *it); /* for i in range(…): a counter, no list (5.8); consumes args */
int v2_is_builtin(V f, const char *name);

/* -- f-strings ----------------------------------------------------------------------------------- */

int v2_fstr_text(V *v, int fixed, int site); /* v becomes its text; fixed: -1 none, else the decimals */

/* -- output, builtins (builtins.c) ------------------------------------------------------------- */

int v2_out(const char *p, size_t n); /* 1: an IOError (a reader that went away ends the run) */
int v2_out_now(const char *p, size_t n); /* written at once, what is held first */
int v2_out_flush(void);
int v2_errout(const char *p, size_t n); /* 0, or the errno of a failed write (EPIPE ends the run) */
int v2_write_all(int fd, const char *p, size_t n);
Str *v2_lossy(const char *s, size_t n);   /* as Rust's String::from_utf8_lossy */
void v2_shown_path(Buf *b, const char *p, size_t n); /* a path as messages show it (2.1) */
void v2_shell_word(Buf *b, const char *s, size_t n);
size_t v2_read_cap(void);
int v2_io_fail(Buf *msg, Buf *hint); /* an IOError of msg, with hint (NULL: none), both taken */
int v2_shorthand(const char *p, size_t n, Buf *msg, Buf *hint);
int v2_unexpanded_hint(const char *p, size_t n, Buf *h);
enum { V2_PAST_CAP = -(1 << 20) }; /* (no errno) */
int v2_read_on(int fd, Buf *b, size_t cap);
void v2_shown_text(Buf *b, const char *p, size_t n); /* a message as the report shows it (2.4) */
Str *v2_script_dir_of(int site);
extern const char *v2_program_dir; /* the program's folder, when it isn't the executable's */
void v2_start_line(void);
void v2_report_text(const char *p, size_t n); /* V2's own stderr text: errors ignored */
int v2_main(int argc, char **argv, const Program *p);
_Noreturn void v2_exit(int code);

/* -- the runtime a program with blocks carries (host.c, 23.6) ------------------------------------ */

/* A block with args reached (12.1): what comes before they are evaluated (*go false: the reach
 * is over, its value null, its args not evaluated), then the block with them (consumed), its
 * value into *out (null unless want). env: the scope there. */
int v2_block_begin(uint32_t file, uint32_t offset, int site, V *go);
int v2_block(uint32_t file, uint32_t offset, V *args, int n, int want, int site, Frame *env, V *out);
/* `import … from` at file offset `lo` (13.4): its n local names' values into out[], which
 * v2_decl_named declares as constants of f. */
int v2_engine_import(uint32_t file, uint32_t lo, int site, int n, V *out);
void v2_decl_named(Frame *f, Str *name, V *v);
/* A file's top level, for the runtime's `v2` routes (13.6). */
void v2_carried_top(Frame *f);
/* A foreign function whose method `name` is called: what the runtime reaches instead (a waiting
 * import settled, the object of an imported class), into *o, or the runtime's error. */
int v2_follow(V *o, Str *name, int site);
/* An arg of a definition block failed (12.1): the runtime keeps v2_err as the block's error and
 * gives back the error to raise. Returns 1. */
int v2_block_failed(uint32_t file, uint32_t offset, int site);
/* What V2 does with a foreign value, done by the runtime. They borrow their values, but for a
 * call's arguments, which it consumes. */
int v2_foreign_call(V f, Str *method, V *pos, int n, V *named, Str *const *names, int nn, int site, V *out);
int v2_foreign_member(V o, Str *name, int site, V *out);
int v2_foreign_set_member(V o, Str *name, V v, int site);
int v2_foreign_index(V o, V k, int site, V *out);
int v2_foreign_slice(V o, V ends, int site, V *out);
int v2_foreign_set_index(V o, V k, V v, int site);
int v2_foreign_len(V v, int site, V *out);
int v2_foreign_str(Buf *b, V v, int site);
int v2_foreign_to_data(V v, int site, V *out);
int v2_foreign_eq(V a, V b);
#define V2_IT_FOREIGN 5 /* an Iter's kind: `for … in h` (11.4) */
void v2_foreign_iter(Iter *it, int site);
int v2_foreign_next(V *x, Iter *it, int two, V *a, V *b); /* 1: an item; 0: done; -1: an error */
void v2_foreign_free(Foreign *f);
void v2_errx_free(ErrX *x);
int v2_errx_eq(const ErrX *a, const ErrX *b); /* the same error in the runtime */
/* A TypeError about the handle h with what 11.7 adds to it: the operation as h's own language
 * writes it (py, js or lua); for an operator's operands a, b the same example for each, or that
 * an integer beyond 64 bits stays in its block (9.1). Each returns 1. */
int v2_handle_fail(V h, const char *py, const char *js, const char *lua, const char *fmt, ...);
int v2_operand_fail(V a, V b, const char *example, const char *fmt, ...);
/* int(h), float(h), the :.2f format (5.10): the TypeError, and what to write instead. */
int v2_number_fail(V h, int is_int, const char *fmt, ...);
/* f(h) where f takes a str: a pathlib.Path or a JS URL, whose text is str(h) (5.10). */
int v2_str_handle_fail(V h, const char *f, const char *param);
_Noreturn void v2_carried_exit(int code);
_Noreturn void v2_carried_stop(int code); /* at once, as when the output's reader went away (6.5) */
/* What native code buffered for stdout, written by the runtime that carries the program before
 * the program writes (16.7): 0, an errno, or -1 (a compiled block's own stream failed). */
int v2_carried_flush_native(void);
int v2_carried_echo(int off); /* input(echo: false) through the runtime: its stop paths know (6.5) */
void v2_out_held(void); /* what is held for stdout, written: the runtime's interrupt path (6.5) */
int v2_out_flush_held(void); /* before a call of the runtime: V2's output, not native code's (16.7) */
int v2_out_ended(void);       /* the end of the output: 1 output lost (reported), 2 its reader gone */
void v2_out_fork_lock(int lock); /* parallel (5.15): the output lock held while copies are made */
void v2_out_in_copy(void);       /* in a copy: the lock let go of, what the program held dropped */
double v2_now(void);             /* in seconds, by a clock that only goes on */
#ifdef V2_CARRIED
/* After an interrupt the program stops where the run's interpreter does (6.5): before a catch or
 * a finally, a file builtin, stderr text and a diagnostic. */
extern const volatile unsigned char *v2_interrupted;
void v2_carried_stopped(void);
#define V2_STOP_POINT() do { if (*v2_interrupted) v2_carried_stopped(); } while (0)
#else
#define V2_STOP_POINT() ((void)0)
#endif
/* The runtime's builtin `name` with the n args (`call` with id 0): has_lang; exec and parallel,
 * whose program and copies the run's watchdog stops on Ctrl+Z and ends with the run (6.5). */
int v2_carried_builtin(const char *name, V *a, int n, int site, V *out);
void v2_share_last_bytes(volatile unsigned char *any, volatile unsigned char *err, volatile double *wrote_at);
void v2_setup(int argc, char **argv, const Program *p);
int v2_run_entry(void);
void v2_kind_text(Buf *b, Err *e); /* `ForeignError: ZeroDivisionError` when the foreign class is known (2.4) */
void v2_frame_text(Buf *b, TraceEnt t);

/* -- the arguments of builtins and methods ----------------------------------------------------- */

static inline int v2_arg_str(V v, const char *f, const char *param, Str **out) {
    if (V2_HANDLE(v)) return v2_str_handle_fail(v, f, param);
    if (v.t != T_STR) return v2_fail("TypeError", "%s() argument '%s' must be a str, got %s", f, param, v2_type_name(v));
    *out = (Str *)v.o;
    return 0;
}
static inline int v2_arg_int(V v, const char *f, const char *param, int64_t *out) {
    if (v.t != T_INT) return v2_no_int(v, f, param);
    *out = v.i;
    return 0;
}
static inline int v2_arg_bool(V v, const char *f, const char *param, int *out) {
    if (v.t != T_BOOL) return v2_fail("TypeError", "%s() argument '%s' must be a bool, got %s", f, param, v2_type_name(v));
    *out = (int)v.i;
    return 0;
}
/* Index i, from the end when negative, as a place in `len` items; 0: out of range. */
static inline int v2_place(int64_t i, size_t len, size_t *n) {
    int64_t k = i;
    if (i < 0 && __builtin_add_overflow(i, (int64_t)len, &k)) return 0;
    if (k < 0 || (uint64_t)k >= len) return 0;
    *n = (size_t)k;
    return 1;
}

#endif
