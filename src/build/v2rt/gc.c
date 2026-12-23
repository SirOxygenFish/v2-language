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

#include <fcntl.h>
#include <stdlib.h>
#include <unistd.h>

enum { BLACK = 0, GRAY = 1, WHITE = 2, COLOR = 3, MARKED = 4 };

static Obj **roots; /* the marked ones, NULL for one that was freed; `Obj.pad2` is its place */
static size_t nroots, roots_cap;
static size_t live, dead; /* the last collection: containers found alive, objects freed */
static size_t limit = 10000, next = 10000; /* look through roots at so many; collect when so many are left */
static size_t left, every = 10000;         /* the last collection left so many; the next comes after as many more */
/* Memory sets a collection off too, as few marked ones may hold a lot: when the program has `full` bytes, which is
 * looked at once `taken` were asked of malloc. */
#define MORE ((size_t)64 << 20)
static size_t full = MORE, taken = MORE;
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

static void look(void);

void v2_mark(Obj *o) {
    if ((nroots >= limit || v2_taken >= taken) && !collecting && !v2_freeing()) look();
    if (nroots == roots_cap) {
        roots_cap = roots_cap ? roots_cap * 2 : 1024;
        roots = v2_realloc(roots, roots_cap * sizeof(Obj *));
    }
    o->gc = MARKED;
    o->pad2 = (uint32_t)nroots;
    roots[nroots++] = o;
}

/* A marked object is freed: its place is emptied. */
void v2_gc_forget(Obj *o) {
    roots[o->pad2] = NULL;
    while (nroots && !roots[nroots - 1]) nroots--;
    o->gc = 0;
}

static void close_up(void) {
    size_t w = 0;
    for (size_t i = 0; i < nroots; i++) {
        if (!roots[i]) continue;
        roots[i]->pad2 = (uint32_t)w;
        roots[w++] = roots[i];
    }
    nroots = w;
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
static void drop(Obj *o) {
    dead += o->rc == 1;
    v2_decref_obj(o);
}

static void drop_plain(V v) {
    if (V2_ISOBJ(v.t) && !container(v.o)) drop(v.o);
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
                drop(&d->e[i].k->h);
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
        if (V2_CARRY && e->x) v2_errx_free(e->x);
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
        if (color(o) != WHITE) continue;
        paint(o, BLACK);
        if (o->gc) roots[o->pad2] = NULL;
        push(garbage, o);
        kids.n = 0;
        children(o, &kids);
        for (size_t i = 0; i < kids.n; i++) push(&work, kids.p[i]);
    }
}

static void collect(void) {
    collecting = 1;
    live = dead = 0;
    for (size_t i = 0; i < nroots; i++) mark_gray(roots[i]);
    for (size_t i = 0; i < nroots; i++) scan(roots[i]);
    Stack garbage = {0};
    for (size_t i = 0; i < nroots; i++)
        if (roots[i]) collect_white(roots[i], &garbage);
    /* Two passes: what each garbage object holds that isn't garbage goes first, while every
     * garbage object can still be read (one freed early would be read by the next's), then
     * their memory. */
    for (size_t i = 0; i < garbage.n; i++) {
        garbage.p[i]->gc = 0;
        release_white(garbage.p[i]);
    }
    for (size_t i = 0; i < garbage.n; i++) v2_obj_free(garbage.p[i]);
    dead += garbage.n;
    free(garbage.p);
    close_up();
    collecting = 0;
}

/* The memory the program has, in bytes; 0 when the system doesn't say. */
static size_t memory(void) {
    char t[128];
    int fd = open("/proc/self/statm", O_RDONLY | O_CLOEXEC);
    ssize_t n = fd < 0 ? 0 : read(fd, t, sizeof t - 1);
    if (fd >= 0) close(fd);
    t[n > 0 ? n : 0] = 0;
    char *pages = t + strcspn(t, " ");
    return strtoull(pages, NULL, 10) * (size_t)sysconf(_SC_PAGESIZE);
}

static void look(void) {
    close_up();
    size_t has = v2_taken >= taken ? memory() : 0;
    if (nroots < next && has < full) {
        if (v2_taken >= taken) taken = v2_taken + (full - has > MORE / 4 ? full - has : MORE / 4);
        limit = nroots + nroots / 2 + 100;
        if (limit < next) limit = next;
        return;
    }
    if (has >= full && nroots - left < every) every = nroots - left;
    collect();
    /* What lives costs each mark O(1), however big it is: unless this one freed more than it walked for nothing,
     * the next comes once as many are marked as it found alive, or memory has doubled. After one that memory set
     * off, the others come as soon, for as long as they pay: what they free is used again first, so memory
     * grows only with more garbage than that. */
    int paid = dead >= live + 100;
    if (!paid) every = 10000;
    left = nroots;
    limit = next = nroots + (every == 10000 && live > every ? live : every);
    if (has) {
        has = memory();
        full = has + (paid || has < MORE ? MORE : has);
        taken = v2_taken + MORE;
    }
}
