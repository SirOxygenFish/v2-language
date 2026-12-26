/* The cycle collector (INTERNALS 23.3): trial deletion, as Bacon and Rajan's synchronous
 * collector does it, from the containers a cycle may go through. A container refers to older ones
 * when it is made; only a later store can make it refer to a newer one, so every cycle has a list or
 * dict that a container was stored in afterwards, or a function's own scope (a cycle through a scope
 * goes through a function made in it). Those are marked (host.c marks a value that comes back from the
 * runtime holding itself), and once there are enough of them, each one's graph is counted again
 * without its inner references (gray), what keeps a count is alive with all it reaches (black), and
 * the rest (white) is garbage, freed. Containers: lists, dicts, functions, frames and errors; strings
 * and bytes hold nothing. Worklists, not recursion: a chain a million long is fine. */
#include "v2rt.h"

#include <stdlib.h>

enum { BLACK = 0, GRAY = 1, WHITE = 2, COLOR = 3, MARKED = 4 };

static Obj **roots; /* the marked ones, NULL for one that was freed; `Obj.at` is its place */
static size_t nroots, roots_cap;
/* A collection comes once `next` marked ones are left without the freed ones (`roots` is looked through at `limit`), or
 * once the values have `full` bytes, as few marked ones may hold a lot. */
#define MARKS ((size_t)10000)
#define MORE ((size_t)64 << 20)
static size_t limit = MARKS, next = MARKS, full = MORE;
static size_t live; /* what the last collection walked and found alive: bytes, about, without texts and lists of numbers */
static int collecting;
int v2_freeing(void);
void v2_sweep(int on);

static int color(Obj *o) { return o->gc & COLOR; }
static void paint(Obj *o, int c) { o->gc = (uint8_t)((o->gc & ~COLOR) | c); }

static void child_v(Objs *s, V v) {
    if (V2_ISOBJ(v.t) && v2_container(v.o)) v2_objs_push(s, v.o);
}

/* The containers o refers to, onto s; how many values this looked at. */
static size_t children(Obj *o, Objs *s) {
    switch (o->kind) {
    case T_LIST: {
        List *l = (List *)o;
        if (l->h.form) return 0;
        for (size_t i = 0; i < l->len; i++) child_v(s, l->items[i]);
        return l->len;
    }
    case T_DICT: {
        Dict *d = (Dict *)o;
        for (size_t i = 0; i < d->used; i++)
            if (d->e[i].k) child_v(s, d->e[i].v);
        return d->used;
    }
    case T_FUNC: {
        Func *f = (Func *)o;
        if (f->env && v2_container(&f->env->h)) v2_objs_push(s, &f->env->h);
        return 1;
    }
    case T_ERROR: {
        Err *e = (Err *)o;
        child_v(s, e->data);
        child_v(s, e->cause);
        return 2;
    }
    case T_FRAME: {
        Frame *f = (Frame *)o;
        for (int i = 0; i < f->l->n; i++)
            if (f->s[i].t != T_EMPTY) child_v(s, f->s[i]);
        if (f->parent && v2_container(&f->parent->h)) v2_objs_push(s, &f->parent->h);
        return (size_t)f->l->n;
    }
    }
    return 0;
}

/* -- the roots ---------------------------------------------------------------------------------- */

static void look(void);

void v2_mark(Obj *o) {
    if ((nroots >= limit || v2_held >= full) && !collecting && !v2_freeing()) look();
    if (nroots == roots_cap) {
        roots_cap = roots_cap ? roots_cap * 2 : 1024;
        roots = v2_realloc(roots, roots_cap * sizeof(Obj *));
    }
    o->gc = MARKED;
    o->at = (uint32_t)nroots;
    roots[nroots++] = o;
}

/* A marked object is freed: its place is emptied. */
void v2_gc_forget(Obj *o) {
    roots[o->at] = NULL;
    while (nroots && !roots[nroots - 1]) nroots--;
    o->gc = 0;
}

static void close_up(void) {
    size_t w = 0;
    for (size_t i = 0; i < nroots; i++) {
        if (!roots[i]) continue;
        roots[i]->at = (uint32_t)w;
        roots[w++] = roots[i];
    }
    nroots = w;
}

/* -- the phases --------------------------------------------------------------------------------- */

static Objs work, kids;

/* root and all it reaches painted c, `by` added to the count of each for every reference to it from there. */
static inline __attribute__((always_inline)) void paint_all(Obj *root, int c, int by) {
    if (color(root) == c) return;
    paint(root, c);
    v2_objs_push(&work, root);
    while (work.n) {
        Obj *o = work.p[--work.n];
        kids.n = 0;
        size_t values = children(o, &kids);
        if (c == BLACK) live += 128 + values * sizeof(V);
        for (size_t i = 0; i < kids.n; i++) {
            Obj *k = kids.p[i];
            k->rc += by;
            if (color(k) != c) {
                paint(k, c);
                v2_objs_push(&work, k);
            }
        }
    }
}

static void scan(Obj *root) {
    Objs todo = {0};
    v2_objs_push(&todo, root);
    while (todo.n) {
        Obj *o = todo.p[--todo.n];
        if (color(o) != GRAY) continue;
        if (o->rc > 0) {
            paint_all(o, BLACK, 1);
            continue;
        }
        paint(o, WHITE);
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) v2_objs_push(&todo, kids.p[i]);
    }
    free(todo.p);
}

static void collect_white(Obj *root, Objs *garbage) {
    v2_objs_push(&work, root);
    while (work.n) {
        Obj *o = work.p[--work.n];
        if (color(o) != WHITE) continue;
        paint(o, BLACK);
        if (o->gc) roots[o->at] = NULL;
        v2_objs_push(garbage, o);
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) v2_objs_push(&work, kids.p[i]);
    }
}

static void collect(void) {
    collecting = 1;
    live = 0;
    for (size_t i = 0; i < nroots; i++) paint_all(roots[i], GRAY, -1);
    for (size_t i = 0; i < nroots; i++) scan(roots[i]);
    Objs garbage = {0};
    for (size_t i = 0; i < nroots; i++)
        if (roots[i]) collect_white(roots[i], &garbage);
    /* Two passes: what each garbage object holds that isn't garbage goes first, while every
     * garbage object can still be read (one freed early would be read by the next's), then
     * their memory. */
    v2_sweep(1);
    for (size_t i = 0; i < garbage.n; i++) {
        garbage.p[i]->gc = 0;
        v2_let_go_plain(garbage.p[i]);
    }
    for (size_t i = 0; i < garbage.n; i++) v2_obj_free(garbage.p[i]);
    v2_sweep(0);
    free(garbage.p);
    close_up();
    collecting = 0;
}

static void look(void) {
    close_up();
    if (nroots < next && v2_held < full) {
        limit = nroots + nroots / 2 + 100;
        if (limit < next) limit = next;
        return;
    }
    collect();
    /* The next one walks what lives again: it comes after a mark for every 160 bytes of that (a list of two), or after as
     * many new bytes, so each mark and each byte pays for O(1) of the walk. */
    limit = next = nroots + (live / 160 > MARKS ? live / 160 : MARKS);
    full = v2_held + (live > MORE ? live : MORE);
}
