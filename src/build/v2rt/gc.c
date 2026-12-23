/* The cycle collector (INTERNALS 23.3): trial deletion, as Bacon and Rajan's synchronous
 * collector does it. A container whose count goes down without reaching 0 is a possible root of
 * a garbage cycle; once there are enough of them, each root's graph is counted again without its
 * inner references (gray), what keeps a count is alive with all it reaches (black), and the rest
 * (white) is garbage, freed. Containers: lists, dicts, functions, frames and errors; strings and
 * bytes hold nothing. Worklists, not recursion: a chain a million long is fine. */
#include "v2rt.h"

#include <stdlib.h>

enum { BLACK = 0, GRAY = 1, WHITE = 2, PURPLE = 3, COLOR = 3, BUFFERED = 4 };
_Static_assert((PURPLE | BUFFERED) == V2_QUEUED, "v2rt.h's V2_QUEUED");

static Obj **roots;
static size_t nroots, roots_cap, limit = 10000, live;
static int collecting;
int v2_freeing(void);

static int container(Obj *o) { return o->kind >= T_LIST && o->kind != T_STR && o->kind != T_BYTES && o->rc < V2_IMMORTAL; }
static int color(Obj *o) { return o->gc & COLOR; }
static void paint(Obj *o, int c) { o->gc = (uint8_t)((o->gc & ~COLOR) | c); }

/* -- worklist ----------------------------------------------------------------------------------- */

typedef struct Stack {
    Obj **p;
    size_t n, cap;
} Stack;

static void push(Stack *s, Obj *o) {
    if (s->n == s->cap) {
        s->cap = s->cap ? s->cap * 2 : 256;
        s->p = v2_realloc(s->p, s->cap * sizeof(Obj *));
    }
    s->p[s->n++] = o;
}

static void child_v(Stack *s, V v) {
    if (V2_ISOBJ(v.t) && container(v.o)) push(s, v.o);
}

/* The containers o refers to, onto s. */
static void children(Obj *o, Stack *s) {
    switch (o->kind) {
    case T_LIST: {
        List *l = (List *)o;
        for (size_t i = 0; i < l->len; i++) child_v(s, l->items[i]);
        break;
    }
    case T_DICT: {
        Dict *d = (Dict *)o;
        for (size_t i = 0; i < d->used; i++)
            if (d->e[i].k) child_v(s, d->e[i].v);
        break;
    }
    case T_FUNC: {
        Func *f = (Func *)o;
        if (f->env && container(&f->env->h)) push(s, &f->env->h);
        break;
    }
    case T_ERROR: {
        Err *e = (Err *)o;
        child_v(s, e->data);
        child_v(s, e->cause);
        break;
    }
    case T_FRAME: {
        Frame *f = (Frame *)o;
        for (int i = 0; i < f->l->n; i++)
            if (f->s[i].t != T_EMPTY) child_v(s, f->s[i]);
        if (f->parent && container(&f->parent->h)) push(s, &f->parent->h);
        break;
    }
    }
}

/* -- the roots ---------------------------------------------------------------------------------- */

static void collect(void);

void v2_maybe_cycle(Obj *o) {
    if (o->gc & BUFFERED) {
        paint(o, PURPLE);
        return;
    }
    o->gc = PURPLE | BUFFERED;
    if (nroots == roots_cap) {
        roots_cap = roots_cap ? roots_cap * 2 : 1024;
        roots = v2_realloc(roots, roots_cap * sizeof(Obj *));
    }
    o->pad2 = (uint32_t)nroots;
    roots[nroots++] = o;
    if (nroots >= limit && !collecting && !v2_freeing()) collect();
}

/* An object freed while a root: its place is emptied. */
void v2_gc_forget(Obj *o) {
    if ((o->gc & BUFFERED) && o->pad2 < nroots && roots[o->pad2] == o) roots[o->pad2] = NULL;
    o->gc = 0;
}

/* -- the phases --------------------------------------------------------------------------------- */

static Stack work, kids;

static void mark_gray(Obj *root) {
    if (color(root) == GRAY) return;
    paint(root, GRAY);
    push(&work, root);
    while (work.n) {
        Obj *o = work.p[--work.n];
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) {
            Obj *c = kids.p[i];
            c->rc--;
            if (color(c) != GRAY) {
                paint(c, GRAY);
                push(&work, c);
            }
        }
    }
}

static void scan_black(Obj *root) {
    paint(root, BLACK);
    push(&work, root);
    while (work.n) {
        Obj *o = work.p[--work.n];
        live++;
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) {
            Obj *c = kids.p[i];
            c->rc++;
            if (color(c) != BLACK) {
                paint(c, BLACK);
                push(&work, c);
            }
        }
    }
}

static void scan(Obj *root) {
    Stack todo = {0};
    push(&todo, root);
    while (todo.n) {
        Obj *o = todo.p[--todo.n];
        if (color(o) != GRAY) continue;
        if (o->rc > 0) {
            scan_black(o);
            continue;
        }
        paint(o, WHITE);
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) push(&todo, kids.p[i]);
    }
    free(todo.p);
}

/* What a white object holds that isn't a container (strings), and its arrays: its containers
 * are white too, or black with the reference already taken off their count. The object itself
 * is freed by the caller, after every white object's turn. */
static void drop_plain(V v) {
    if (V2_ISOBJ(v.t) && !container(v.o)) v2_decref_obj(v.o);
}

static void release_white(Obj *o) {
    switch (o->kind) {
    case T_LIST: {
        List *l = (List *)o;
        for (size_t i = 0; i < l->len; i++) drop_plain(l->items[i]);
        v2_arr_free(l->items, l->cap * sizeof(V));
        break;
    }
    case T_DICT: {
        Dict *d = (Dict *)o;
        for (size_t i = 0; i < d->used; i++)
            if (d->e[i].k) {
                v2_decref_obj(&d->e[i].k->h);
                drop_plain(d->e[i].v);
            }
        v2_arr_free(d->e, d->cap * sizeof(DEnt));
        if (d->idx) free(d->idx);
        break;
    }
    case T_FUNC: break;
    case T_ERROR: {
        Err *e = (Err *)o;
        v2_decref_obj(&e->kind->h);
        v2_decref_obj(&e->msg->h);
        drop_plain(e->data);
        drop_plain(e->cause);
        if (e->hint) v2_decref_obj(&e->hint->h);
        if (e->detail) v2_decref_obj(&e->detail->h);
        for (int i = 0; i < e->ntrace; i++)
            if (e->trace[i].name) v2_decref_obj(&e->trace[i].name->h);
        free(e->trace);
        break;
    }
    case T_FRAME: {
        Frame *f = (Frame *)o;
        for (int i = 0; i < f->l->n; i++)
            if (f->s[i].t != T_EMPTY) drop_plain(f->s[i]);
        break;
    }
    }
}

static void collect_white(Obj *root, Stack *garbage) {
    push(&work, root);
    while (work.n) {
        Obj *o = work.p[--work.n];
        if (color(o) != WHITE || (o->gc & BUFFERED)) continue;
        paint(o, BLACK);
        push(garbage, o);
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) push(&work, kids.p[i]);
    }
}

static void collect(void) {
    collecting = 1;
    live = 0;
    /* Roots that went back up, or black again: no longer candidates. */
    size_t w = 0;
    for (size_t i = 0; i < nroots; i++) {
        Obj *o = roots[i];
        if (!o) continue;
        if (color(o) == PURPLE) {
            o->pad2 = (uint32_t)w;
            roots[w++] = o;
        } else {
            o->gc &= (uint8_t)~BUFFERED;
        }
    }
    nroots = w;
    for (size_t i = 0; i < nroots; i++) mark_gray(roots[i]);
    for (size_t i = 0; i < nroots; i++) scan(roots[i]);
    Stack garbage = {0};
    for (size_t i = 0; i < nroots; i++) {
        Obj *o = roots[i];
        o->gc &= (uint8_t)~BUFFERED;
        collect_white(o, &garbage);
    }
    nroots = 0;
    /* Two passes: what each garbage object holds that isn't garbage goes first, while every
     * garbage object can still be read (one freed early would be read by the next's), then
     * their memory. */
    for (size_t i = 0; i < garbage.n; i++) {
        garbage.p[i]->gc = 0;
        release_white(garbage.p[i]);
    }
    for (size_t i = 0; i < garbage.n; i++) v2_obj_free(garbage.p[i]);
    free(garbage.p);
    /* The next collection once as many roots came as this one found alive (and walked again for
     * nothing): what lives costs each root O(1), however big it is. */
    limit = live > 10000 ? live : 10000;
    collecting = 0;
}
