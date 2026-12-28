/* Values: memory, strings, bytes, lists, dicts and their canonical text (INTERNALS 5.1, 5.10). */
#include "v2rt.h"

#include <errno.h>
#include <float.h>

#include <malloc.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/auxv.h>
#include <unistd.h>

/* -- memory ------------------------------------------------------------------------------------ */

/* Out of memory: what Rust's allocator says, then an abort, as `v2 FILE` ends. */
_Noreturn static void out_of_memory(size_t n) {
    char msg[96];
    int k = snprintf(msg, sizeof msg, "memory allocation of %zu bytes failed\n", n);
    if (write(2, msg, (size_t)k) < 0) {
    }
    abort();
}

/* Whether malloc mapped p's block by itself: it begins 16 bytes into a page, with glibc's mark for that in the word before. (One of
 * its heap may lie there too.) */
static int mapped(const void *p) {
    return (uintptr_t)p % 4096 == 16 && *(const volatile size_t *)((uintptr_t)p - sizeof(size_t)) & 2;
}

/* malloc asks the kernel for each big block by itself and gives it the free end of its heap
 * back: a loop's values then cost a page fault for every 4 KB, each round. Once a block that it mapped so is freed whole, those of
 * up to its size come from the heap, and twice as much stays there. */
static size_t taught, most_gone = 1 << 16; /* the biggest block of its own that malloc was taught, the biggest that was let go of */

/* Whether malloc mapped the empty block of n bytes: one from a hole in its heap teaches it nothing. */
static int at_hand(size_t n) {
    void *volatile whole = malloc(n);
    int own = mapped(whole);
    free(whole);
    if (n > taught) taught = n;
    return own;
}

/* p has n bytes. A big block may never be freed whole (a text is cut to its length), or the next one is longer, or there are two:
 * so where one came mapped, an empty one of four times its size is freed (twice as much may be free in the heap, which would teach
 * nothing), of up to 32 MB, where malloc stops learning. */
static void big(const void *p, size_t n) {
    const size_t most = ((size_t)32 << 20) - 8192;
    if (n >= 1 << 17 && n < most && mapped(p)) at_hand(4 * n < most ? 4 * n : most);
}

void *v2_alloc(size_t n) {
    void *p = malloc(n ? n : 1);
    if (!p) out_of_memory(n);
    big(p, n);
    return p;
}

/* One that grows past twice the biggest that was let go of gets a block of its own, as if malloc had been taught nothing: there it
 * grows without a copy, and many side by side leave no holes. (One over malloc's limit is cut, before any of it is touched.) */
void *v2_realloc(void *p, size_t n) {
    if (n < taught && n > 2 * most_gone && p && !mapped(p)) {
        size_t old = malloc_usable_size(p);
        void *volatile q = old < n ? malloc(taught + 4096) : NULL;
        if (q) {
            q = realloc(q, n);
            memcpy(q, p, old);
            free(p);
            return q;
        }
    }
    void *q = realloc(p, n ? n : 1);
    if (!q) out_of_memory(n);
    return q;
}

void v2_gc_forget(Obj *o);

/* Freeing is iterative (5.1): an object whose count reaches 0 goes on a list, linked by the counts, that
 * the outermost free empties, so a value nested a million levels deep can't overflow the stack. */
static Obj *dead;
static int freeing;

/* Objects of up to 288 bytes come from the freed ones of their size (in 16 bytes, `Obj.small`), and
 * those from chunks of 64 KB: malloc and free are most of what a short string or a small list costs.
 * So do the items of a list and the entries of a dict (`v2_arr`), whose size is what `cap` says. */
#define CHUNK ((size_t)1 << 16)
Obj *v2_freed[SMALL];
static char *fresh;
static size_t fresh_left;

/* The bytes of memory that values have (gc.c collects when there are many more): a large block by its size, small ones
 * by the 64 KB they come from, as counting each costs a program 4 to 7%. The small ones that a collection frees are set
 * apart in batches of 64 KB (`spare`, linked by the second word of a batch's first block): a batch counts again when it
 * is used. */
size_t v2_held;
static Obj *spare[SMALL];
#define BATCH(c) (CHUNK / ((c) * 16)) /* blocks in one of class c */

/* A chunk of 64 KB, at a multiple of that, begins with this: the bytes cut from it, once no more are, and, in `give_back`, those
 * free again and where their blocks are, a bit for each 16 bytes. */
typedef struct Chunk {
    struct Chunk *next;
    uint32_t cut, free;
    uint64_t at[CHUNK / 1024];
} Chunk;
#define CHUNK_OF(o) ((Chunk *)((uintptr_t)(o) & ~(uintptr_t)(CHUNK - 1)))
#define ROOM (CHUNK - 16 - sizeof(Chunk)) /* (malloc's own 16 bytes: the next one lies right behind) */
static Chunk *chunks;
static size_t nchunks, look_at = 128;

static inline void block_free(void *p, size_t c) {
#ifdef V2_DEBUG
    memset(p, 0xDB, c * 16); /* (so that what still reads it finds no value) */
#endif
    *(Obj **)p = v2_freed[c];
    v2_freed[c] = p;
}

/* `give_back` comes when the chunks have doubled. (A copy of the program asks for this too: it would get its own copy of all the
 * free blocks it was given.) */
void v2_look_later(void) { look_at = nchunks > 64 ? nchunks * 2 : 128; }

/* A freed block serves its own size only, so chunks that are free again go back to malloc. The free blocks of the others come back
 * into the lists in the order they lie in: in any other one each is a cache miss, for the values made of them and at the next look.
 * In each 64 MB (malloc's heap for a thread is made of such pieces) the free one that lies last stays: malloc would give the end of
 * its heap to the kernel, a page fault for each 4 KB when the next values need it. */
#define PIECE(p) ((uintptr_t)(p) >> 26 & 63)
static void give_back(void) {
    Chunk *last[64] = {0};
    for (size_t c = 1; c < SMALL; c++)
        for (Obj *o = v2_freed[c]; o; o = *(Obj **)o) {
            Chunk *p = CHUNK_OF(o);
            size_t i = (uintptr_t)o % CHUNK / 16;
            p->at[i / 64] |= 1ull << i % 64;
            p->free += (uint32_t)c * 16;
            ((size_t *)o)[1] = c;
        }
    memset(v2_freed, 0, sizeof v2_freed);
    for (Chunk *p = chunks; p; p = p->next)
        if (p->free == p->cut && p > last[PIECE(p)]) last[PIECE(p)] = p;
    for (Chunk **at = &chunks, *p; (p = *at);) {
        if (p->free == p->cut && p != last[PIECE(p)]) {
            *at = p->next;
            free(p);
            nchunks--;
            v2_held -= CHUNK;
            continue;
        }
        for (size_t i = p->free ? CHUNK / 1024 : 0; i--;)
            for (; p->at[i]; p->at[i] &= ~(1ull << 63 >> __builtin_clzll(p->at[i]))) {
                char *o = (char *)p + (i * 64 + 63 - (size_t)__builtin_clzll(p->at[i])) * 16;
                block_free(o, ((size_t *)o)[1]);
            }
        p->free = 0;
        at = &p->next;
    }
    v2_look_later();
}

/* The first block of a batch of class c, or NULL and `fresh` has room again. */
static __attribute__((noinline)) Obj *batch(size_t c) {
    Obj *o = spare[c];
    if (o) {
        spare[c] = ((Obj **)o)[1];
        v2_freed[c] = *(Obj **)o;
        v2_held += BATCH(c) * c * 16;
        return o;
    }
    if (chunks) chunks->cut = (uint32_t)(ROOM - fresh_left);
    if (nchunks >= look_at) give_back();
    void *p = NULL, *others[3] = {0};
    /* (Asked for a multiple of 64 KB, malloc looks for twice as much, so the hole that one chunk left would never serve again.
     * The first holes it finds may be others': those are held while it looks on.) */
    for (int i = 0; i < 3 && !p && (p = malloc(CHUNK - 16)) && (uintptr_t)p % CHUNK; i++) others[i] = p, p = NULL;
    size_t few = (uintptr_t)others[0] % CHUNK + 40;
    for (int i = 0; i < 3; i++) free(others[i]);
    if (!p) {
        /* (Twice as much is more than 128 KB: malloc would map each by itself. A page more than it looks for: what is free in its heap
         * may do for the lesson, which teaches it nothing then, but never for the lesson alone.) */
        static int told;
        if (!told) told = at_hand(2 * CHUNK + 4096);
        if (posix_memalign(&p, CHUNK, CHUNK - 16)) out_of_memory(CHUNK);
        /* An older glibc (Ubuntu 22.04's) sets the few bytes behind it apart, up to 1 KB by where the place it found began, and the
         * next chunk wouldn't lie there. Made longer than what it sets apart, they join what follows. */
        void *volatile behind = few <= 1032 ? malloc(few) : NULL;
        if (behind == (char *)p + CHUNK) behind = realloc(behind, 2000);
        free(behind);
    }
    *(Chunk *)p = (Chunk){.next = chunks};
    chunks = p;
    nchunks++;
    fresh = (char *)p + sizeof(Chunk);
    fresh_left = ROOM;
    v2_held += CHUNK;
    return NULL;
}

/* A block of c times 16 bytes, c from 1 to SMALL - 1. */
static inline void *block(size_t c) {
    Obj *o = v2_freed[c];
    if (o) {
        v2_freed[c] = *(Obj **)o;
        return o;
    }
    if (fresh_left < c * 16 && (o = batch(c))) return o;
    o = (Obj *)fresh;
    fresh += c * 16;
    fresh_left -= c * 16;
    return o;
}

void *v2_new_block(size_t c) { return block(c); }

/* Before and after a collection frees: the small blocks it freed are set apart. */
void v2_sweep(int on) {
    static Obj *kept[SMALL];
    if (on) {
        memcpy(kept, v2_freed, sizeof v2_freed);
        memset(v2_freed, 0, sizeof v2_freed);
        return;
    }
    for (size_t c = 1; c < SMALL; c++) {
        for (Obj *o = v2_freed[c], *end = o; o; o = end = v2_freed[c]) {
            size_t n = 1;
            for (; n < BATCH(c) && *(Obj **)end; n++) end = *(Obj **)end;
            if (n < BATCH(c)) {
                *(Obj **)end = kept[c];
                kept[c] = o;
                break;
            }
            v2_freed[c] = *(Obj **)end;
            *(Obj **)end = NULL;
            ((Obj **)o)[1] = spare[c];
            spare[c] = o;
            v2_held -= BATCH(c) * c * 16;
        }
        v2_freed[c] = kept[c];
    }
}

/* A block of malloc's, of n bytes, is let go of: once 4 MB went so, 4 MB stay at the end of its heap, for a program that makes many
 * values anew (a table in each round). Not from the start: lists that only grow, side by side, take less while they are mapped. */
static void gone(void *p, size_t n) {
    static size_t sum;
    v2_held -= n;
    free(p);
    if (n > most_gone) most_gone = n;
    if (sum < 4 << 20 && (sum += n) >= 4 << 20 && !at_hand(2 << 20)) sum = 0;
}

void v2_obj_free(Obj *o) {
    if (o->small) {
        block_free(o, o->small);
        return;
    }
    size_t c = o->kind == T_FRAME ? FRAME_SIZE(((Frame *)o)->l->n) / 16 : o->at;
#ifdef V2_DEBUG
    if (c < SMALL) {
        fprintf(stderr, "v2: internal error: the size of a long text or bytes was lost\n");
        abort();
    }
#endif
    gone(o, c * 16);
}

/* An array of so many bytes (NULL for 0), its free, and it with room for more. */
void *v2_arr(size_t bytes) {
    size_t c = (bytes + 15) / 16;
    if (c < SMALL) return c ? block(c) : NULL;
    v2_held += bytes;
    return v2_alloc(bytes);
}

void v2_arr_free(void *p, size_t bytes) {
    size_t c = (bytes + 15) / 16;
    if (c && c < SMALL) {
        block_free(p, c);
        return;
    }
    gone(p, bytes);
}

/* own: it is in its object's block, which keeps the room. */
static inline __attribute__((always_inline)) void *arr_grow(void *p, size_t old, size_t bytes, int own) {
    if ((old + 15) / 16 >= SMALL) {
        v2_held += bytes - old;
        return v2_realloc(p, bytes);
    }
    void *q = v2_arr(bytes);
    if (old) {
        memcpy(q, p, old);
        if (!own) v2_arr_free(p, old);
#ifdef V2_DEBUG
        else memset(p, 0xDB, old);
#endif
    }
    return q;
}

/* A key is most often one written in the program: no write to the count that all its uses share. */
static void drop_key(Str *k) {
    if (k->h.rc < V2_IMMORTAL / 2) v2_decref_obj(&k->h);
}

_Static_assert(sizeof(List) % 16, "blocks are 16 bytes and their multiples");
#define INDEX_SIZE(cap) (sizeof(Index) + (cap) * sizeof(DIdx))

void v2_items_free(List *l) {
    void *p = l->h.form ? V2_NUMS(l) : l->items;
    if (p != OWN_ITEMS(l)) v2_arr_free(p, l->h.form ? l->cap * v2_width(l->h.form) : l->cap * sizeof(V));
}

static inline __attribute__((always_inline)) void dict_arrays_free(Dict *d) {
    if (!d->own) v2_arr_free(d->e, d->cap * sizeof(DEnt));
    if (d->idx) gone(d->idx, INDEX_SIZE(d->idx->cap));
}

void v2_free_flat(Obj *o) {
    List *l = o->kind == T_LIST ? (List *)o : NULL;
    Dict *d = l ? NULL : (Dict *)o;
#ifdef V2_DEBUG
    int bad = o->gc; /* (Marked, a container was stored in it.) */
    for (size_t i = 0; l && i < l->len; i++) bad |= V2_ISOBJ(v2_it(l, i).t);
    for (size_t i = 0; d && i < d->used; i++) bad |= !d->e[i].k || d->e[i].k->h.rc < V2_IMMORTAL / 2 || V2_ISOBJ(d->e[i].v.t);
    if (bad) {
        fprintf(stderr, "v2: internal error: a list or a dict that should hold nothing holds something\n");
        abort();
    }
#endif
    if (l) v2_items_free(l);
    else dict_arrays_free(d);
    v2_obj_free(o);
}

static inline __attribute__((always_inline)) void let(V v, int plain) {
    if (!(plain && V2_ISOBJ(v.t) && v2_container(v.o))) v2_dec(v);
}

/* What o holds is let go of, and its arrays are freed. `plain`: o is garbage, and a container in it is too, or has the
 * reference taken off its count already (gc.c). */
static inline __attribute__((always_inline)) void let_go(Obj *o, int plain) {
    switch (o->kind) {
    case T_BYTES: {
        Bytes *b = (Bytes *)o;
        if (b->p != (uint8_t *)(b + 1)) v2_arr_free(b->p, b->len);
        break;
    }
    case T_FOREIGN:
        if (V2_CARRY) v2_foreign_free((Foreign *)o);
        break;
    case T_LIST: {
        List *l = (List *)o;
        for (V *x = l->items, *end = x + (l->h.form ? 0 : l->len); x < end; x++) let(*x, plain);
        v2_items_free(l);
        break;
    }
    case T_DICT: {
        Dict *d = (Dict *)o;
        for (DEnt *e = d->e, *end = e + d->used; e < end; e++) {
            if (e->k) {
                drop_key(e->k);
                let(e->v, plain);
            }
        }
        dict_arrays_free(d);
        break;
    }
    case T_FUNC: {
        Func *f = (Func *)o;
        if (!plain && f->env) v2_decref_obj(&f->env->h);
        break;
    }
    case T_ERROR: {
        Err *e = (Err *)o;
        v2_decref_obj(&e->kind->h);
        v2_decref_obj(&e->msg->h);
        let(e->data, plain);
        let(e->cause, plain);
        if (e->hint) v2_decref_obj(&e->hint->h);
        if (e->detail) v2_decref_obj(&e->detail->h);
        for (int i = 0; i < e->ntrace; i++)
            if (e->trace[i].name) v2_decref_obj(&e->trace[i].name->h);
        v2_arr_free(e->trace, (size_t)e->ntrace * sizeof(TraceEnt));
        if (V2_CARRY && e->x) v2_errx_free(e->x);
        break;
    }
    case T_FRAME: {
        Frame *f = (Frame *)o;
        for (int i = 0; i < f->l->n; i++)
            if (f->s[i].t != T_EMPTY) let(f->s[i], plain);
        if (!plain && f->parent) v2_decref_obj(&f->parent->h);
        break;
    }
    }
}

static void free_one(Obj *o) {
    if (o->gc) v2_gc_forget(o);
    let_go(o, 0);
    v2_obj_free(o);
}

void v2_let_go_plain(Obj *o) { let_go(o, 1); }

int v2_freeing(void) { return freeing; }

static __attribute__((noinline)) void str_free(Str *s) {
    if (s->cap) gone(s->p, s->cap);
    v2_obj_free(&s->h);
}

static __attribute__((noinline)) void free_rest(Obj *o) {
    if (freeing) {
        *(Obj **)o = dead;
        dead = o;
        return;
    }
    freeing = 1;
    free_one(o);
    while ((o = dead)) {
        dead = *(Obj **)o;
        free_one(o);
    }
    freeing = 0;
}

void v2_free(Obj *o) {
    if (o->kind != T_STR) free_rest(o);
    else if (o->small && !((Str *)o)->cap) block_free(o, o->small);
    else str_free((Str *)o);
}

static inline __attribute__((always_inline)) void *obj_new(size_t size, int kind) {
    size_t c = (size + 15) / 16;
    Obj *o;
    if (c < SMALL) {
        o = block(c);
        o->rc = 1;
        o->head = V2_HEAD(kind, c);
    } else {
        o = v2_alloc(size);
        *o = (Obj){1, {{.kind = (uint8_t)kind, .at = (uint32_t)c}}};
        v2_held += c * 16;
    }
    return o;
}

void *v2_obj_new(size_t size, int kind) { return obj_new(size, kind); }

/* -- strings ----------------------------------------------------------------------------------- */

static inline __attribute__((always_inline)) Str *str_alloc(size_t n) {
    Str *s = obj_new(sizeof(Str) + n + 1, T_STR);
    s->len = n;
    s->cap = 0;
    s->chars = -1;
    s->p = (char *)(s + 1);
    s->p[n] = 0;
    return s;
}

Str *v2_str_alloc(size_t n) { return str_alloc(n); }

Str *v2_str_new(const char *p, size_t n) {
    Str *s = str_alloc(n);
    s->chars = v2_counted(v2_bytes((char *)(s + 1), p, n), n);
    return s;
}

Char1 v2_char1[128];

Str *v2_str_char(const char *p, size_t n) {
    unsigned char c = (unsigned char)p[0];
    if (c < 128) {
        Char1 *one = &v2_char1[c];
        if (!one->s.p) {
            one->s = (Str){{V2_IMMORTAL, {{T_STR, 0, 1, 0}}}, 1, 0, 1, one->p};
            one->p[0] = (char)c;
        }
        return &one->s;
    }
    Str *s = v2_str_new(p, n);
    s->chars = 1;
    return s;
}

/* x, below 10^8, as its eight digits, the first in the lowest byte: its two halves at once, then the two
 * pairs of each, then the two digits of each pair. */
static inline uint64_t eight(uint64_t x) {
    x = x < 10000 ? x << 32 : x / 10000 | x % 10000 << 32;
    uint64_t tens = x * 10486 >> 20 & 0x0000007f0000007f;
    x = tens | (x - tens * 100) << 16;
    tens = x * 103 >> 10 & 0x000f000f000f000f;
    return tens | (x - tens * 10) << 8;
}

#define E8 UINT64_C(100000000)

size_t v2_int_text(char *to, int64_t i) {
    uint64_t u = i < 0 ? 0 - (uint64_t)i : (uint64_t)i, first = u < E8 ? u : u < E8 * E8 ? u / E8 : u / (E8 * E8);
    size_t n = i < 0;
    to[0] = '-';
    /* The first digits, without the zeros ahead of them; then the rest by eight. */
    uint64_t d = eight(first);
    int zeros = __builtin_ctzll(d | UINT64_C(1) << 56) / 8;
    d = (d | 0x3030303030303030) >> zeros * 8;
    memcpy(to + n, &d, 8);
    n += 8 - (size_t)zeros;
    for (uint64_t by = u < E8 ? 0 : u < E8 * E8 ? 1 : E8; by; by /= E8, n += 8) {
        d = eight(u / by % E8) | 0x3030303030303030;
        memcpy(to + n, &d, 8);
    }
    return n;
}

Str *v2_str_int(int64_t i) {
    char t[24];
    size_t n = v2_int_text(t, i);
    Str *s = str_alloc(n);
    memcpy(s->p, t, n < 16 ? 16 : 24); /* (Its block has room for them.) */
    s->p[n] = 0;
    s->chars = (int64_t)n;
    return s;
}

/* Made at once, all its pieces known (5.4). */
Str *v2_join(const Piece *g, int k) {
    size_t n = 0;
    for (int i = 0; i < k; i++) n += g[i].n;
    Str *s = str_alloc(n);
    char *to = s->p;
    uint64_t bits = 0;
    for (int i = 0; i < k; i++) {
        bits |= v2_bytes(to, g[i].p, g[i].n);
        to += g[i].n;
    }
    s->chars = v2_counted(bits, n);
    return s;
}

/* Whether all of up to 16 bytes are ASCII. */
static inline int short_ascii(const char *p, size_t n) {
    uint64_t a = 0, b = 0;
    if (n >= 8) {
        a = v2_word(p);
        b = v2_word(p + n - 8);
    } else if (n >= 4) {
        a = v2_half(p) | v2_half(p + n - 4);
    } else if (n) {
        a = (unsigned char)(p[0] | p[n / 2] | p[n - 1]);
    }
    return ((a | b) & V2_HIGH) == 0;
}

static int64_t utf8_chars(const char *p, size_t n) {
    if (n <= 16 && short_ascii(p, n)) return (int64_t)n;
    size_t i = 0;
    /* Eight bytes at a time, less those that go on with a character (10xxxxxx). */
    while (i + 8 <= n && !(v2_word(p + i) & V2_HIGH)) i += 8;
    int64_t c = (int64_t)n;
    for (; i + 8 <= n; i += 8) {
        uint64_t w = v2_word(p + i), on = (w & ~w << 1 & V2_HIGH) >> 7;
        c -= (int64_t)(on * 0x0101010101010101u >> 56); /* (their sum) */
    }
    for (; i < n; i++) c -= ((unsigned char)p[i] & 0xC0) == 0x80;
    return c;
}

/* (r may be x's own.) */
void v2_str_grow(V *x, Str *r) {
    r->h.rc++;
    v2_str_append(x, r->p, r->len);
    v2_decref_obj(&r->h);
}

/* s += piece (5.1): in place when the slot's string is held by nothing else. A count of characters that is known is kept
 * up, so len() of a text that grows isn't a walk each time (5.4), but not through a piece longer than the text: one put
 * together from pieces is counted when it is asked for that, not with each of them. */
void v2_str_append(V *slot, const char *p, size_t n) {
    Str *s = (Str *)slot->o;
    int64_t chars = s->chars >= 0 && n <= s->len ? s->chars + utf8_chars(p, n) : -1;
    if (s->h.rc == 1) {
        size_t need = s->len + n + 1;
        if (s->cap == 0) {
            size_t cap = need * 2;
            char *q = v2_alloc(cap);
            memcpy(q, s->p, s->len);
            s->p = q;
            s->cap = cap;
            v2_held += cap;
        } else if (need > s->cap) {
            size_t cap = s->cap * 2;
            while (cap < need) cap *= 2;
            s->p = v2_realloc(s->p, cap);
            v2_held += cap - s->cap;
            s->cap = cap;
        }
        v2_bytes(s->p + s->len, p, n);
        s->len += n;
        s->p[s->len] = 0;
        if (s->h.small) s->h.at = 0; /* (its hash) */
        s->chars = chars;
        return;
    }
    Str *t = v2_str_alloc(s->len + n);
    t->chars = chars;
    memcpy(t->p, s->p, s->len);
    memcpy(t->p + s->len, p, n);
    uint8_t konst = slot->konst;
    v2_rel(slot);
    *slot = v2_str(t);
    slot->konst = konst;
}

/* The byte n characters after the character at byte i. */
static size_t skip(const char *p, size_t i, int64_t n) {
    while (n--) {
        unsigned char b = (unsigned char)p[i];
        i += b < 0x80 ? 1 : b < 0xE0 ? 2 : b < 0xF0 ? 3 : 4;
    }
    return i;
}

/* The byte of character 64 * k. It is kept, and those before it, for the 8 texts last asked, so that a loop over s[i] doesn't
 * walk from the start each time (a run: strings.rs). A text only grows at its end, so what is kept stays right; its
 * `gc` says that the marks at its address are its own, as a text freed since may have left some. */
#define STEP 64
static size_t mark(Str *s, size_t k) {
    static struct {
        Str *s;
        size_t *at, n, cap;
    } kept[8], *m;
    static unsigned next;
    if (!m || m->s != s) {
        int j = 0;
        while (j < 8 && kept[j].s != s) j++;
        if (j == 8) {
            j = next++ % 8;
            s->h.gc = 0;
        }
        m = &kept[j];
        m->s = s;
    }
    if (!s->h.gc) m->n = 0;
    s->h.gc = 1;
    for (; m->n <= k; m->n++) {
        if (m->n == m->cap) m->at = v2_realloc(m->at, (m->cap = m->cap ? m->cap * 2 : 64) * sizeof *m->at);
        m->at[m->n] = m->n ? skip(s->p, m->at[m->n - 1], STEP) : 0;
    }
    return m->at[k];
}

size_t v2_str_byte(Str *s, int64_t ch) {
    int64_t left = v2_str_chars(s) - ch;
    if (s->chars == (int64_t)s->len) return (size_t)ch;
    if (left < STEP && left < ch) {
        size_t i = s->len;
        while (left) left -= ((unsigned char)s->p[--i] & 0xC0) != 0x80;
        return i;
    }
    return ch < 4 * STEP ? skip(s->p, 0, ch) : skip(s->p, mark(s, (size_t)ch / STEP), ch % STEP);
}

Str *v2_str_cstr(const char *p) { return v2_str_new(p, strlen(p)); }

int64_t v2_str_chars(Str *s) {
    if (s->chars < 0) s->chars = utf8_chars(s->p, s->len);
    return s->chars;
}

/* -- bytes, lists ------------------------------------------------------------------------------ */

Bytes *v2_bytes_new(const uint8_t *p, size_t n) {
    Bytes *b = v2_bytes_alloc(n);
    if (n) memcpy(b->p, p, n);
    return b;
}

Bytes *v2_bytes_alloc(size_t n) {
    Bytes *b = v2_obj_new(sizeof(Bytes) + n + 1, T_BYTES);
    b->len = n;
    b->p = (uint8_t *)(b + 1);
    return b;
}

/* A list with room for cap items, or NULL when memory has none (range(), `*`: their ValueError). */
List *v2_list_try(int form, size_t cap) {
    size_t width = v2_width(form);
    if (cap * width < SMALL * 16 && cap < SMALL * 16) return v2_nums_new(form, cap);
    void *items = cap <= SIZE_MAX / width ? malloc(cap * width) : NULL;
    if (!items) return NULL;
    big(items, cap * width);
    v2_held += cap * width;
    List *l = v2_nums_new(form, 0);
    l->cap = cap;
    l->items = form ? V2_HIDE(items) : items;
    return l;
}

/* A string of n bytes to fill, or NULL when memory has none. */
Str *v2_str_try(size_t n) {
    size_t c = (sizeof(Str) + n + 1 + 15) / 16;
    if (c < SMALL) return v2_str_alloc(n);
    Str *s = malloc(c * 16);
    if (!s) return NULL;
    big(s, c * 16);
    v2_held += c * 16;
    s->h = (Obj){1, {{.kind = T_STR, .at = (uint32_t)c}}};
    s->len = n;
    s->cap = 0;
    s->chars = -1;
    s->p = (char *)(s + 1);
    s->p[n] = 0;
    return s;
}

static inline __attribute__((always_inline)) List *list_new(int form, size_t cap) {
    size_t bytes = cap * v2_width(form);
    int own = bytes <= OWN_BYTES;
    List *l = obj_new(sizeof(List) + (own ? bytes : 0), V2_LIST_OF(form));
    l->len = 0;
    l->cap = cap;
    l->items = own ? OWN_ITEMS(l) : v2_arr(bytes);
    if (form) l->items = V2_HIDE(l->items);
    return l;
}

List *v2_list_new(size_t cap) { return list_new(0, cap); }

List *v2_nums_new(int form, size_t cap) { return list_new(form, cap); }

List *v2_list_like(const List *l, size_t cap) { return list_new(l->h.form, cap); }

void v2_copy_values(V *to, const V *from, size_t n) {
    /* (Few of them one by one: a wide read of an int just written waits for its store.) */
    if (n <= 16) {
        for (size_t k = 0; k < n; k++) v2_copy(&from[k], &to[k]);
        return;
    }
    memcpy(to, from, n * sizeof(V));
    const V *end = from + n;
    for (; end - from >= 4; from += 4) {
        if (!((from[0].w | from[1].w | from[2].w | from[3].w) & 0xFC)) continue; /* all below T_STR */
        for (int k = 0; k < 4; k++) v2_inc(from[k]);
    }
    for (; from < end; from++) v2_inc(*from);
}

/* The same of n numbers of that width. */
static inline void copy_nums(void *to, const void *from, size_t n, size_t width) {
    if ((n && width < 8) || n > 16) {
        memcpy(to, from, n * width);
        return;
    }
    for (size_t k = 0; k < n; k++) ((uint64_t *)to)[k] = ((const uint64_t *)from)[k];
}

void v2_copy_nums(void *to, const void *from, size_t n, size_t width) { copy_nums(to, from, n, width); }

List *v2_list_from(const V *x, size_t n) {
    List *l = v2_list_new(n);
    v2_copy_values(l->items, x, n);
    l->len = n;
    return l;
}

List *v2_list_part(const List *l, size_t at, size_t n) {
    if (!l->h.form) return v2_list_from(l->items + at, n);
    size_t width = v2_width(l->h.form);
    List *to = list_new(l->h.form, n);
    copy_nums(V2_NUMS(to), (char *)V2_NUMS(l) + at * width, n, width);
    to->len = n;
    return to;
}

void v2_pack(V *v, int form) {
    List *l = (List *)v->o;
    if (v->t != T_LIST || l->h.form) return;
    size_t width = v2_width(form), bytes = l->cap * sizeof(V);
    void *p = l->items;
    const V *from = p;
#ifdef V2_DEBUG
    for (size_t i = 0; i < l->len; i++) v2_fits(form, from[i].t);
#endif
    for (size_t i = 0; i < l->len; i++) memcpy((char *)p + i * width, &from[i].i, sizeof(double)); /* (A bool is its first byte.) */
    l->h.form = (uint8_t)form;
    l->items = V2_HIDE(p);
    l->cap = bytes / width;
    if (l->len * width >= SMALL * 16) { /* (The rest goes back to malloc.) */
        l->items = V2_HIDE(v2_realloc(p, l->len * width));
        l->cap = l->len;
        v2_held -= bytes - l->len * width;
    }
}

List *v2_list_values(const List *l) {
    if (!l->h.form) return v2_list_from(l->items, l->len);
    List *to = v2_list_new(l->len);
    for (; to->len < l->len; to->len++) to->items[to->len] = v2_it(l, to->len);
    return to;
}

void v2_list_push(List *l, V v) {
    v2_stored(&l->h, v.t);
    v2_list_add(l, v);
}

static __attribute__((noinline)) void nums_grow(List *l) {
    size_t bytes = l->cap * v2_width(l->h.form);
    void *p = V2_NUMS(l);
    l->items = V2_HIDE(arr_grow(p, bytes, bytes * 2, p == OWN_ITEMS(l)));
    l->cap *= 2;
}

void v2_list_grow(List *l) {
    if (!l->cap) { /* (The first room is of 4 `V`s, whatever the form.) */
        l->items = v2_arr(4 * sizeof(V));
        l->cap = l->h.form ? 4 * sizeof(V) / v2_width(l->h.form) : 4;
        if (l->h.form) l->items = V2_HIDE(l->items);
        return;
    }
    if (l->h.form) {
        nums_grow(l);
        return;
    }
    l->items = arr_grow(l->items, l->cap * sizeof(V), l->cap * 2 * sizeof(V), l->items == OWN_ITEMS(l));
    l->cap *= 2;
}

void v2_list_add(List *l, V v) { v2_put(v2_room(l), v); }

void v2_list_more(List *l, V v) {
    if (!l->h.form) {
        v2_list_push(l, v);
        return;
    }
    (void)v2_num_room(l, 0);
    v2_put_it(l, l->len - 1, v);
}

/* -- dicts (5.1's DictMap: insertion order, holes for removed entries) -------------------------- */

/* The interpreter's (KeyHash): a multiply and a fold a word, from numbers picked at start, so keys
 * that come from outside (JSON) can't be chosen to collide. */
static uint64_t secret, by;

static inline uint64_t fold(uint64_t h, uint64_t x) {
    unsigned __int128 m = (unsigned __int128)(h ^ x) * by;
    return (uint64_t)m ^ (uint64_t)(m >> 64);
}

static inline __attribute__((always_inline)) uint64_t hash(const char *p, size_t n) {
    uint64_t h = secret;
    if (n >= 8) {
        for (size_t at = 0; at < n - 8; at += 8) h = fold(h, v2_word(p + at));
        h = fold(h, v2_word(p + n - 8));
    } else if (n >= 4) {
        h = fold(h, v2_half(p) << 32 | v2_half(p + n - 4));
    } else if (n) {
        h = fold(h, (uint64_t)(unsigned char)p[0] << 16 | (uint64_t)(unsigned char)p[n / 2] << 8 | (unsigned char)p[n - 1]);
    }
    return fold(h, n);
}

/* k's hash, never 0: kept in `at`, which a long text made while the program runs has for its size. */
static inline uint32_t hash_of(Str *k) {
    if (k->h.small && k->h.at) return k->h.at;
    uint32_t h = (uint32_t)hash(k->p, k->len);
    h += h == 0;
    if (k->h.small) k->h.at = h;
    return h;
}
#define LONG_KEY (SMALL * 16 - 16 - sizeof(Str)) /* from this length on `at` may be a size */

/* k's hash to look for it in d. A long key's isn't kept (`small`), and a dict without an index does without: 0 then. */
static inline uint32_t hash_in(const Dict *d, Str *k) { return k->h.small || d->idx ? hash_of(k) : 0; }

/* (Usually the very text: a key written in the program is one string wherever it is written.) */
static inline int key_is(const Str *a, const Str *k) { return a == k || (a->len == k->len && v2_same(a->p, k->p, k->len)); }

/* In the first place without a key: one that had a deleted key is taken again, or a key put in and removed over and over
 * would leave a row of them to pass. */
static inline void index_put(Index *idx, DIdx x) {
    size_t last = idx->cap - 1, at = x.hash & last;
    while (idx->at[at].slot > 0) at = (at + 1) & last;
    if (idx->at[at].slot) idx->tomb--;
    idx->at[at] = x;
}

/* The index made again for the slots there are, without the deleted ones: from the old one when no
 * slot has moved, else from the keys. */
static void index_rebuild(Dict *d, int moved) {
    Index *old = d->idx;
    d->idx = NULL;
    if (d->used > 8) {
        size_t cap = 16;
        while (cap < (size_t)d->used * (old ? 3 : 2)) cap *= 2; /* one that grows: room for half as many again, deleted ones included */
        d->idx = v2_alloc(INDEX_SIZE(cap));
        v2_held += INDEX_SIZE(cap);
        memset(d->idx, 0, INDEX_SIZE(cap));
        d->idx->cap = cap;
        if (old && !moved) {
            for (size_t i = 0; i < old->cap; i++)
                if (old->at[i].slot > 0) index_put(d->idx, old->at[i]);
        } else {
            for (size_t j = 0; j < d->used; j++)
                if (d->e[j].k) index_put(d->idx, (DIdx){(int32_t)j + 1, hash_of(d->e[j].k)});
        }
    }
    if (old) v2_held -= INDEX_SIZE(old->cap);
    free(old);
}

/* The slot of key k, whose hash is h, or -1; *pos is where the index holds it. */
static inline __attribute__((always_inline)) long find(const Dict *d, const Str *k, uint32_t h, size_t *pos) {
    if (!d->idx) {
        for (size_t j = 0; j < d->used; j++) {
            Str *a = d->e[j].k;
            if (a && ((a->h.at ? a->h.at : hash_of(a)) == h || k->len >= LONG_KEY) && key_is(a, k)) return (long)j;
        }
        return -1;
    }
    size_t last = d->idx->cap - 1;
    for (size_t at = h & last;; at = (at + 1) & last) {
        DIdx x = d->idx->at[at];
        if (x.slot == 0) return -1;
        if (x.hash == h && x.slot > 0 && key_is(d->e[x.slot - 1].k, k)) {
            if (pos) *pos = at;
            return x.slot - 1;
        }
    }
}

/* The dict methods' names, a bit for each first byte and length: a key without its bit is none of them. */
static uint64_t method_names;

static int name_bit(const Str *k) { return (int)(((unsigned char)k->p[0] * 7 + k->len) % 64); }

void v2_dict_setup(void) {
    uint64_t random[2] = {0x9e3779b97f4a7c15ull, 0xd1b54a32d192ed03ull};
    const void *from = (const void *)getauxval(AT_RANDOM); /* 16 bytes the kernel picks for each process */
    if (from) memcpy(random, from, sizeof random);
    secret = random[0];
    by = random[1] | 1;
    for (int i = 0; i < v2_prog->methods[T_DICT - T_STR].n; i++) method_names |= UINT64_C(1) << name_bit(v2_prog->methods[T_DICT - T_STR].m[i].name);
}

Dict *v2_dict_sized(size_t cap) {
    int own = cap <= FEW_ENTRIES;
    Dict *d = obj_new(sizeof(Dict) + (own ? cap * sizeof(DEnt) : 0), T_DICT);
    d->n = d->used = 0;
    d->cap = (uint32_t)cap;
    d->named = 0;
    d->own = (uint8_t)own;
    d->e = own ? OWN_ENTRIES(d) : v2_arr(cap * sizeof(DEnt));
    d->idx = NULL;
    return d;
}

static void like(V v, V *to) {
    if (v.t >= T_LIST) v2_like(v.o, to);
    else v2_put(to, v);
}

/* A new list or dict as k, a literal of values that are all written out; each one in it is new too. */
void v2_like(const Obj *k, V *to) {
    if (k->kind == T_LIST) {
        const List *from = (const List *)k;
        List *l = from->h.form ? v2_list_part(from, 0, from->len) : v2_list_new(from->len);
        for (; l->len < from->len; l->len++) like(from->items[l->len], &l->items[l->len]);
        V2_SET(*to, T_LIST, o, &l->h);
        return;
    }
    const Dict *from = (const Dict *)k;
    Dict *d = v2_dict_sized(from->n);
    for (size_t i = 0; i < from->n; i++) {
        d->e[i].k = from->e[i].k;
        like(from->e[i].v, &d->e[i].v);
    }
    d->n = d->used = from->n;
    d->named = from->named;
    if (d->used > 8) index_rebuild(d, 1);
    V2_SET(*to, T_DICT, o, &d->h);
}

/* Its entries, holes and index as they are. */
Dict *v2_dict_copy(Dict *d) {
    Dict *c = v2_dict_sized(d->used);
    if (d->used) memcpy(c->e, d->e, d->used * sizeof(DEnt));
    for (size_t i = 0; i < d->used; i++)
        if (d->e[i].k) {
            d->e[i].k->h.rc++;
            v2_inc(d->e[i].v);
        }
    c->n = d->n;
    c->used = d->used;
    c->named = d->named;
    if (d->idx) {
        size_t bytes = INDEX_SIZE(d->idx->cap);
        c->idx = memcpy(v2_alloc(bytes), d->idx, bytes);
        v2_held += bytes;
    }
    return c;
}

static __attribute__((noinline)) V *get_far(Dict *d, Str *k, uint32_t h) {
    long j = find(d, k, h, NULL);
    return j < 0 ? NULL : &d->e[j].v;
}

/* The value of k, whose hash is h. (What needs a call is in get_far: a function that calls nothing saves no registers.) */
static __attribute__((noinline)) V *get(Dict *d, Str *k, uint32_t h) {
    const DEnt *e = d->e, *end = e + d->used;
    if (d->idx) {
        size_t last = d->idx->cap - 1, at = h & last;
        for (DIdx x; (x = d->idx->at[at]).hash != h || x.slot <= 0; at = (at + 1) & last)
            if (x.slot == 0) return NULL;
        e += d->idx->at[at].slot - 1;
        end = e + 1;
    }
    for (; e < end; e++) {
        const Str *a = e->k;
        if (a == k) return (V *)&e->v;
        if (!a || (a->h.at && a->h.at != h)) continue;
        return a->h.at && a->len == k->len && k->len <= 16 && v2_same(a->p, k->p, k->len) ? (V *)&e->v : get_far(d, k, h);
    }
    /* (An index finds an entry by its hash: that is a long key here, and k may come after it.) */
    return k->len < LONG_KEY && !d->idx ? NULL : get_far(d, k, h);
}

V *v2_dict_get(Dict *d, Str *k) { return get(d, k, hash_in(d, k)); }

/* The keys that dicts made of data share: the program's own strings, so that a lookup has the very key it asks for, and
 * those met since. By hash, at most half full. */
static Str **keys;
static size_t nkeys, keys_cap;
#define LONGEST_SHARED 32

static __attribute__((noinline)) void own_keys(void) {
    for (keys_cap = 256; keys_cap < 4 * (size_t)v2_prog->nstrs;) keys_cap *= 2;
    keys = memset(v2_alloc(keys_cap * sizeof *keys), 0, keys_cap * sizeof *keys);
    for (Str *s = v2_prog->strs, *end = s + v2_prog->nstrs; s < end; s++) {
        if (s->len > LONGEST_SHARED) continue;
        size_t at = hash_of(s) & (keys_cap - 1);
        while (keys[at]) at = (at + 1) & (keys_cap - 1);
        keys[at] = s;
        nkeys++;
    }
}

Str *v2_key(const char *p, size_t n) {
    if (n > LONGEST_SHARED) return v2_str_new(p, n);
    if (!keys) own_keys();
    uint32_t h = (uint32_t)hash(p, n);
    h += h == 0;
    size_t at = h & (keys_cap - 1);
    for (Str *k; (k = keys[at]); at = (at + 1) & (keys_cap - 1)) {
        if (k->h.at != h || k->len != n || !v2_same(k->p, p, n)) continue;
        k->h.rc++;
        return k;
    }
    Str *k = v2_str_new(p, n);
    k->h.at = h;
    if (nkeys < keys_cap / 2) {
        k->h.rc++;
        keys[at] = k;
        nkeys++;
    }
    return k;
}

void v2_dict_set(Dict *d, Str *k, V v) {
    v2_stored(&d->h, v.t);
    v2_dict_put(d, k, v);
}

/* A key that d doesn't have, with its hash. */
static void add_hashed(Dict *d, Str *k, V v, uint32_t h) {
    if (d->used == d->cap) {
        size_t cap = d->cap ? (size_t)d->cap * 2 : 4;
        if (cap > INT32_MAX) out_of_memory(cap * sizeof(DEnt)); /* (`DIdx.slot`) */
        d->e = arr_grow(d->e, d->cap * sizeof(DEnt), cap * sizeof(DEnt), d->own);
        d->cap = (uint32_t)cap;
        d->own = 0;
    }
    d->e[d->used].k = k;
    v2_put(&d->e[d->used].v, v);
    d->used++;
    d->n++;
    d->named |= method_names >> name_bit(k) & 1;
    if (d->used <= 8) return;
    if (!d->idx) {
        index_rebuild(d, 1);
        return;
    }
    if ((d->used + d->idx->tomb) * 2 > d->idx->cap) index_rebuild(d, 0);
    index_put(d->idx, (DIdx){(int32_t)d->used, h});
}

void v2_dict_add(Dict *d, Str *k, V v) { add_hashed(d, k, v, hash_of(k)); }

void v2_dict_put(Dict *d, Str *k, V v) {
    uint32_t h = hash_in(d, k);
    long j = find(d, k, h, NULL);
    if (j < 0) {
        add_hashed(d, k, v, h);
        return;
    }
    V old = d->e[j].v;
    v2_put(&d->e[j].v, v);
    v2_dec(old);
    v2_decref_obj(&k->h);
}

int v2_dict_remove(Dict *d, Str *k, V *out) {
    size_t pos = 0;
    long j = find(d, k, hash_in(d, k), &pos);
    if (j < 0) return 0;
    v2_decref_obj(&d->e[j].k->h);
    d->e[j].k = NULL;
    v2_put(out, d->e[j].v);
    d->n--;
    if (d->idx) {
        d->idx->at[pos].slot = -1;
        d->idx->tomb++;
    }
    /* Holes at the end go at once; the rest once they outnumber the entries (5.1). */
    while (d->used && !d->e[d->used - 1].k) d->used--;
    if (d->used > 2 * (size_t)d->n + 8) {
        uint32_t w = 0;
        for (size_t r = 0; r < d->used; r++)
            if (d->e[r].k) d->e[w++] = d->e[r];
        d->used = w;
        index_rebuild(d, 1);
    } else if (d->idx && (d->used <= 8 || (d->used + d->idx->tomb) * 2 > d->idx->cap)) {
        index_rebuild(d, 0);
    }
    return 1;
}

/* -- types, truthiness ------------------------------------------------------------------------- */

const char *v2_type_name(V v) {
    switch (v.t) {
    case T_NULL: return "null";
    case T_BOOL: return "bool";
    case T_INT: return "int";
    case T_FLOAT: return "float";
    case T_STR: return "str";
    case T_BYTES: return "bytes";
    case T_LIST: return "list";
    case T_DICT: return "dict";
    case T_FUNC: return "func";
    case T_ERROR: return "error";
    case T_FOREIGN: return ((Foreign *)v.o)->func ? "func" : "handle";
    }
    return "?";
}

const char *v2_a_type_name(V v) {
    switch (v.t) {
    case T_NULL: return "null";
    case T_INT: return "an int";
    case T_ERROR: return "an error";
    case T_BOOL: return "a bool";
    case T_FLOAT: return "a float";
    case T_STR: return "a str";
    case T_BYTES: return "a bytes";
    case T_LIST: return "a list";
    case T_DICT: return "a dict";
    case T_FUNC: return "a func";
    case T_FOREIGN: return ((Foreign *)v.o)->func ? "a func" : "a handle";
    }
    return "?";
}

int v2_truthy(V v) {
    switch (v.t) {
    case T_NULL: return 0;
    case T_BOOL: return v.i != 0;
    case T_INT: return v.i != 0;
    case T_FLOAT: return v.f != 0.0;
    case T_STR: return ((Str *)v.o)->len != 0;
    case T_BYTES: return ((Bytes *)v.o)->len != 0;
    case T_LIST: return ((List *)v.o)->len != 0;
    case T_DICT: return ((Dict *)v.o)->n != 0;
    }
    return 1;
}

/* -- text buffers ------------------------------------------------------------------------------ */

/* Room for n bytes more and a NUL. */
void v2_buf_room(Buf *b, size_t n) {
    if (b->len + n + 1 <= b->cap) return;
    size_t cap = b->cap ? b->cap * 2 : 64;
    while (cap < b->len + n + 1) cap *= 2;
    b->p = v2_realloc(b->p, cap);
    b->cap = cap;
}

void v2_buf_add(Buf *b, const char *p, size_t n) {
    v2_buf_room(b, n);
    v2_bytes(b->p + b->len, p, n);
    b->len += n;
    b->p[b->len] = 0;
}

void v2_buf_str(Buf *b, const char *s) { v2_buf_add(b, s, strlen(s)); }

void v2_buf_int(Buf *b, int64_t i) {
    char t[24];
    v2_buf_add(b, t, v2_int_text(t, i));
}

#define SMALL_TEXT 512

/* What fmt gives, *n bytes: in `small` where they and a NUL fit, else malloc'd. */
static char *vfmt(char small[SMALL_TEXT], size_t *n, const char *fmt, va_list ap) {
    va_list again;
    va_copy(again, ap);
    char *p = small;
    *n = (size_t)vsnprintf(small, SMALL_TEXT, fmt, ap);
    if (*n >= SMALL_TEXT) {
        p = v2_alloc(*n + 1);
        vsnprintf(p, *n + 1, fmt, again);
    }
    va_end(again);
    return p;
}

void v2_buf_fmt(Buf *b, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char small[SMALL_TEXT];
    size_t n;
    char *p = vfmt(small, &n, fmt, ap);
    va_end(ap);
    v2_buf_add(b, p, n);
    if (p != small) free(p);
}

/* From this many bytes on what a buffer holds stays where it is: a copy would take its time, and its memory twice. */
#define LONG 16384

Str *v2_buf_take(Buf *b) {
    Str *s;
    if (b->len < LONG) {
        s = v2_str_new(b->p ? b->p : "", b->len);
        free(b->p);
    } else {
        s = obj_new(sizeof(Str), T_STR);
        s->len = b->len;
        s->cap = b->len + 1;
        s->chars = -1;
        big(b->p, b->cap);
        s->p = v2_realloc(b->p, s->cap);
        s->p[s->len] = 0;
        v2_held += s->cap;
    }
    *b = (Buf){0};
    return s;
}

Bytes *v2_buf_bytes(Buf *b) {
    Bytes *s;
    if (b->len < LONG) {
        s = v2_bytes_new((const uint8_t *)(b->p ? b->p : ""), b->len);
        free(b->p);
    } else {
        s = obj_new(sizeof(Bytes), T_BYTES);
        s->len = b->len;
        s->p = v2_realloc(b->p, s->len);
        v2_held += s->len;
    }
    *b = (Buf){0};
    return s;
}

Str *v2_str_vfmt(const char *fmt, va_list ap) {
    char small[SMALL_TEXT];
    size_t n;
    char *p = vfmt(small, &n, fmt, ap);
    Str *s = v2_str_new(p, n);
    if (p != small) free(p);
    return s;
}

/* -- floats as Rust's {:?} prints them (5.10) -------------------------------------------------- */

/* `shortest` in whole numbers, for 1e-5 <= x < 2^53; 0 when x is another. With x = m / 2^s, the
 * decimals of k places nearest to x are N / 10^k for N next to x * 10^k. One reads back as x when it is
 * within half a step of m: |2m * 10^k - N * 2^(s+1)| < 10^k. (Never at half a step: that point has more
 * decimals than x, which is exact sooner.) The first k with one is the shortest form. All of it fits:
 * 2m < 2^54, and k <= 22 (17 digits after four zeros), so 10^k < 2^74. */
static int shortest_exact(double x, char *digits, int *e10, int even) {
    if (!(x >= 1e-5 && x < 9007199254740992.0)) return 0;
    uint64_t bits;
    memcpy(&bits, &x, 8);
    uint64_t m = (bits & 0xfffffffffffffull) | 1ull << 52;
    int s = 1075 - (int)(bits >> 52) + 1; /* of 2m */
    unsigned __int128 v = (unsigned __int128)m << 1, half = (unsigned __int128)1 << (s - 1), near = 1;
    for (int k = 0; k <= 22; k++, v *= 10, near *= 10) {
        uint64_t n = (uint64_t)((v + half) >> s);
        unsigned __int128 back = (unsigned __int128)n << s;
        unsigned __int128 off = v > back ? v - back : back - v;
        if (off >= near) continue;
        /* Below a power of two the floats are closer together. */
        if (off && m == 1ull << 52) return 0;
        if (off == half && even && (n & 1)) n--;
        if (!n) return 0;
        char t[24];
        int len = 0;
        for (uint64_t q = n; q; q /= 10) t[len++] = (char)('0' + q % 10);
        *e10 = len - k;
        int skip = 0;
        while (t[skip] == '0') skip++;
        int out = 0;
        while (len > skip) digits[out++] = t[--len];
        digits[out] = 0;
        return out;
    }
    return 0;
}

/* The shortest digits that read back as x (x > 0, finite), and the exponent e with
 * x = 0.DIGITS * 10^e. Exactly halfway between two such forms, Rust's {:?} rounds away from
 * zero and serde_json's writer (to_json) to even: `even` picks the second. */
static int shortest(double x, char *digits, int *e10, int even) {
    int quick = shortest_exact(x, digits, e10, even);
    if (quick) return quick;
    char buf[64];
    int from = 1;
    if (x >= DBL_MIN) {
        /* A decimal of up to 15 digits survives becoming a float and back, so if x has such a form,
         * these are its digits, and zeros. If not, 16 are needed. */
        snprintf(buf, sizeof buf, "%.14e", x);
        if (strtod(buf, NULL) == x) {
            char *e = strchr(buf, 'e');
            digits[0] = buf[0];
            memcpy(digits + 1, buf + 2, 14);
            int n = 15;
            while (n > 1 && digits[n - 1] == '0') n--;
            digits[n] = 0;
            *e10 = atoi(e + 1) + 1;
            return n;
        }
        from = 16;
    }
    /* 17 digits end it: they read back, unless native code changed the rounding mode. */
    for (int p = from;; p++) {
        snprintf(buf, sizeof buf, "%.*e", p - 1, x);
        int ok = strtod(buf, NULL) == x;
        if (!ok && p < 17) {
            /* At a power of two the interval below is narrower: a neighbour may read back. */
            char *e = strchr(buf, 'e');
            int ex = atoi(e + 1);
            char mant[32];
            int m = 0;
            for (char *q = buf; q < e; q++)
                if (*q >= '0' && *q <= '9') mant[m++] = *q;
            mant[m] = 0;
            for (int dir = -1; dir <= 1 && !ok; dir += 2) {
                char t[32];
                memcpy(t, mant, (size_t)m + 1);
                int k = m - 1, carry = dir;
                while (k >= 0 && carry) {
                    int d = t[k] - '0' + carry;
                    carry = 0;
                    if (d < 0) { d += 10; carry = -1; }
                    if (d > 9) { d -= 10; carry = 1; }
                    t[k--] = (char)('0' + d);
                }
                if (carry || t[0] == '0') continue;
                char cand[64];
                snprintf(cand, sizeof cand, "%c.%se%d", t[0], t + 1, ex);
                if (strtod(cand, NULL) == x) {
                    memcpy(buf, cand, strlen(cand) + 1);
                    ok = 1;
                }
            }
        }
        if (ok && !even) {
            /* Exactly halfway between two forms of p digits (printf rounds the tie to even):
             * Rust's shortest form rounds it away from zero, as long as that reads back too. */
            static char exact[1100];
            char next[64];
            snprintf(next, sizeof next, "%.*e", p, x);
            char *ne = strchr(next, 'e');
            int nd = 0;
            char last = 0;
            for (char *q = next; q < ne; q++)
                if (*q >= '0' && *q <= '9' && nd++ == p) last = *q;
            char m[820];
            int mn = 0;
            char *ee = NULL;
            if (last == '5') {
                snprintf(exact, sizeof exact, "%.800e", x);
                ee = strchr(exact, 'e');
                for (char *q = exact; q < ee && mn < 810; q++)
                    if (*q >= '0' && *q <= '9') m[mn++] = *q;
            }
            int tie = mn > p && m[p] == '5';
            for (int k = p + 1; tie && k < mn; k++) tie = m[k] == '0';
            if (tie) {
                char t[32];
                memcpy(t, m, (size_t)p);
                int k = p - 1, carry = 1;
                while (k >= 0 && carry) {
                    if (t[k] == '9') t[k--] = '0';
                    else { t[k]++; carry = 0; }
                }
                int ex = atoi(ee + 1);
                char cand[64];
                if (carry) snprintf(cand, sizeof cand, "1e%d", ex + 1);
                else snprintf(cand, sizeof cand, "%c.%.*se%d", t[0], p - 1, t + 1, ex);
                if (strtod(cand, NULL) == x) memcpy(buf, cand, strlen(cand) + 1);
            }
        }
        if (ok || p == 17) {
            char *e = strchr(buf, 'e');
            int n = 0;
            for (char *q = buf; q < e; q++)
                if (*q >= '0' && *q <= '9') digits[n++] = *q;
            while (n > 1 && digits[n - 1] == '0') n--;
            digits[n] = 0;
            *e10 = atoi(e + 1) + 1;
            return n;
        }
    }
}

/* The n digits d with the point after the first e of them: 0.0012, 1200.0, 12.5. */
static void plain_digits(Buf *b, const char *d, int n, int e) {
    if (e <= 0) {
        v2_buf_str(b, "0.");
        for (int i = 0; i < -e; i++) v2_buf_add(b, "0", 1);
        v2_buf_add(b, d, (size_t)n);
    } else if (n <= e) {
        v2_buf_add(b, d, (size_t)n);
        for (int i = n; i < e; i++) v2_buf_add(b, "0", 1);
        v2_buf_str(b, ".0");
    } else {
        v2_buf_add(b, d, (size_t)e);
        v2_buf_add(b, ".", 1);
        v2_buf_add(b, d + e, (size_t)(n - e));
    }
}

/* x, finite, as Rust's {:?} writes it, or (`json`) as serde_json does: a tie to even, plain digits from 1e-5 on, a + before
 * an exponent. */
void v2_finite_text(Buf *b, double x, int json) {
    if (x == 0.0) {
        v2_buf_str(b, signbit(x) ? "-0.0" : "0.0");
        return;
    }
    if (x < 0) {
        v2_buf_add(b, "-", 1);
        x = -x;
    }
    char d[32];
    int e;
    int n = shortest(x, d, &e, json);
    if (x >= (json ? 1e-5 : 1e-4) && x < 1e16) {
        plain_digits(b, d, n, e);
        return;
    }
    v2_buf_add(b, d, 1);
    if (n > 1) {
        v2_buf_add(b, ".", 1);
        v2_buf_add(b, d + 1, (size_t)(n - 1));
    }
    v2_buf_fmt(b, json ? "e%+d" : "e%d", e - 1);
}

void v2_float_text(Buf *b, double x) {
    if (isfinite(x)) v2_finite_text(b, x, 0);
    else v2_buf_str(b, isnan(x) ? "nan" : x > 0 ? "inf" : "-inf");
}

/* -- quoting (5.10) ---------------------------------------------------------------------------- */

/* As str() shows a string in a list or a dict. */
static void quoted(Buf *b, const char *s, size_t n) {
    v2_buf_add(b, "\"", 1);
    uint32_t last = 0;
    for (size_t i = 0; i < n;) {
        size_t start = i;
        uint32_t before = last, c = last = v2_utf8_next(s, n, &i);
        switch (c) {
        case '"': v2_buf_str(b, "\\\""); continue;
        case '\\': v2_buf_str(b, "\\\\"); continue;
        case '\n': v2_buf_str(b, "\\n"); continue;
        case '\r': v2_buf_str(b, "\\r"); continue;
        case '\t': v2_buf_str(b, "\\t"); continue;
        }
        if (c == 0x200C || c == 0x200D) {
            /* A joiner stays as it is between two characters it can join. */
            size_t j = i;
            uint32_t after = i < n ? v2_utf8_next(s, n, &j) : 0;
            if (before >= 0x80 && !v2_is_space(before) && after >= 0x80 && !v2_is_space(after)) {
                v2_buf_add(b, s + start, i - start);
                continue;
            }
        }
        if (c < 0x20 || (c >= 0x7F && c <= 0x9F) || v2_is_stand_in(c) || c == 0xA0 || c == 0xAD || c == 0x1680 ||
            (c >= 0x2000 && c <= 0x200F) || (c >= 0x2028 && c <= 0x202F) || (c >= 0x205F && c <= 0x2064) || c == 0x3000 ||
            c == 0xFEFF) {
            v2_buf_fmt(b, "\\u{%x}", c);
            continue;
        }
        v2_buf_add(b, s + start, i - start);
    }
    v2_buf_add(b, "\"", 1);
}

/* As a V2 string literal, for a message: with `\${` for the `${` that "…" would fill in. */
void v2_quoted(Buf *b, const char *s, size_t n) {
    Buf q = {0};
    quoted(&q, s, n);
    for (const char *p = q.p, *at; p; p = at) {
        at = strstr(p + 1, "${");
        v2_buf_add(b, p, at ? (size_t)(at - p) : strlen(p));
        if (at) v2_buf_add(b, "\\", 1);
    }
    free(q.p);
}

static void bytes_repr(Buf *b, Bytes *x) {
    v2_buf_str(b, "b\"");
    for (size_t i = 0; i < x->len; i++) {
        uint8_t c = x->p[i];
        switch (c) {
        case '"': v2_buf_str(b, "\\\""); break;
        case '\\': v2_buf_str(b, "\\\\"); break;
        case '\n': v2_buf_str(b, "\\n"); break;
        case '\r': v2_buf_str(b, "\\r"); break;
        case '\t': v2_buf_str(b, "\\t"); break;
        default:
            if (c >= 0x20 && c <= 0x7e) {
                char ch = (char)c;
                v2_buf_add(b, &ch, 1);
            } else {
                v2_buf_fmt(b, "\\x%02x", c);
            }
        }
    }
    v2_buf_str(b, "\"");
}

/* -- str() (5.10) ------------------------------------------------------------------------------ */

#define MAX_VALUE_DEPTH 1000

static int on_path(Objs *path, Obj *o) {
    for (size_t i = 0; i < path->n; i++)
        if (path->p[i] == o) return 1;
    return 0;
}

/* Where the str() in progress is: a handle's text is asked of its language there (11.3). */
static int repr_site;

/* Another language's object may run V2's code to give its text, and that code may change what is being printed. So a
 * program that carries the runtime prints a copy of each container, made when its text begins, as a run does. */
static int repr_at(Buf *b, V v, Objs *path) {
    V held = V2_NULLV;
    if (V2_FOREIGN(v)) return v2_foreign_str(b, v, repr_site);
    switch (v.t) {
    case T_NULL: v2_buf_str(b, "null"); return 0;
    case T_BOOL: v2_buf_str(b, v.i ? "true" : "false"); return 0;
    case T_INT: v2_buf_int(b, v.i); return 0;
    case T_FLOAT: v2_float_text(b, v.f); return 0;
    case T_STR: quoted(b, ((Str *)v.o)->p, ((Str *)v.o)->len); return 0;
    case T_BYTES: bytes_repr(b, (Bytes *)v.o); return 0;
    case T_FUNC: {
        Func *f = (Func *)v.o;
        if (f->bi) v2_buf_fmt(b, "<builtin %s>", f->bi->name->p);
        else v2_buf_fmt(b, "<func %s>", f->fn->name->p);
        return 0;
    }
    case T_ERROR: {
        Err *e = (Err *)v.o;
        v2_kind_text(b, e);
        v2_buf_str(b, ": ");
        v2_buf_add(b, e->msg->p, e->msg->len);
        return 0;
    }
    case T_LIST:
    case T_DICT: {
        int list = v.t == T_LIST;
        if (on_path(path, v.o)) {
            v2_buf_str(b, list ? "[...]" : "{...}");
            return 0;
        }
        if (path->n >= MAX_VALUE_DEPTH) return v2_fail("RecursionError", "value nested too deeply (or cyclic)");
        v2_objs_push(path, v.o);
        if (V2_CARRY) (list ? v2m_list_copy : v2m_dict_copy)(&v, NULL, repr_site, &held);
        List *l = (List *)(V2_CARRY ? held.o : v.o);
        Dict *d = (Dict *)l;
        v2_buf_add(b, list ? "[" : "{", 1);
        int r = 0;
        for (size_t i = 0, shown = 0, n = list ? l->len : d->used; !r && i < n; i++) {
            if (!list && !d->e[i].k) continue;
            if (shown++) v2_buf_add(b, ", ", 2);
            if (!list) {
                quoted(b, d->e[i].k->p, d->e[i].k->len);
                v2_buf_add(b, ": ", 2);
            }
            r = repr_at(b, list ? v2_it(l, i) : d->e[i].v, path);
        }
        v2_rel(&held);
        if (r) return 1;
        v2_buf_add(b, list ? "]" : "}", 1);
        path->n--;
        return 0;
    }
    }
    return 0;
}

int v2_repr(Buf *b, V v, int site) {
    Objs path = {0};
    int outer = repr_site;
    repr_site = site;
    int r = repr_at(b, v, &path);
    repr_site = outer;
    free(path.p);
    if (r) return site >= 0 ? v2_raise(site) : 1;
    return 0;
}

int v2_str_of(V *v, int site, V *out) {
    if (v->t == T_STR) {
        v2_put(out, *v);
        if (out != v) v->t = T_NULL;
        return 0;
    }
    if (v->t == T_INT) {
        v2_put(out, v2_str(v2_str_int(v->i)));
        return 0;
    }
    Buf b = {0};
    if (v2_repr(&b, *v, site)) {
        free(b.p);
        v2_rel(v);
        return 1;
    }
    v2_rel(v);
    v2_put(out, v2_str(v2_buf_take(&b)));
    return 0;
}

/* The OS's text for errno `e`, as V2 (Rust's io::Error) prints it. */
const char *v2_strerror(int e) {
    /* v2_carried_flush_native's: a compiled block's own stdout stream failed (16.7) */
    if (e < 0) return "a compiled block's write to stdout failed";
    return strerror(e);
}
