/* Frames: slots by position, by name when a slot is empty, and the NameErrors (INTERNALS 5.6, 5.9). */
#include "v2rt.h"

#include <stdio.h>
#include <stdlib.h>

Frame *v2_builtins;

#ifdef V2_DEBUG
void v2_ended(Frame **F, int nf, V *t, int nt, V *L, int nl) {
    int bad = 0;
    for (int i = 0; i < nf; i++) bad |= F[i] != NULL;
    for (int i = 0; i < nt; i++) bad |= V2_ISOBJ(t[i].t);
    for (int i = 0; i < nl; i++) bad |= V2_ISOBJ(L[i].t);
    if (!bad) return;
    fprintf(stderr, "v2: internal error: a function returned while it held something\n");
    abort();
}

void v2_dec_lent(V v) {
    if (V2_ISOBJ(v.t) && v.o->rc < 2) {
        fprintf(stderr, "v2: internal error: nothing holds a value any more that a name or an argument was lent\n");
        abort();
    }
    v2_dec(v);
}

void v2_rel_lent(V *v) {
    v2_dec_lent(*v);
    v->w = T_NULL;
}

void v2_has_object(const Obj *o, const V *v) {
    if (V2_ISOBJ(v->t) && v->o == o) return;
    fprintf(stderr, "v2: internal error: a name got a value that its variable for the object doesn't know of\n");
    abort();
}

void v2_sure(const V *v, unsigned kinds, unsigned items, const char *at) {
    int bad = !(kinds >> v->t & 1);
    const List *l = v->t == T_LIST ? (const List *)v->o : NULL;
    for (size_t i = 0; l && i < l->len && i < 100; i++) bad |= !(items >> l->items[i].t & 1);
    if (!bad) return;
    fprintf(stderr, "v2: internal error: %s: %s value, which the build ruled out (%x, %x)\n", at, v2_a_type_name(*v), kinds, items);
    abort();
}

void v2_fixed(const V *v, size_t least, size_t most, const Str *key, const char *at) {
    if (v->t == T_LIST) {
        List *l = (List *)v->o;
        if (!key && l->len >= least && l->len <= most && (most > FEW_ITEMS || l->items == OWN_ITEMS(l))) return;
    } else if (v->t == T_DICT) {
        Dict *d = (Dict *)v->o;
        const Str *k = least < d->used && d->used <= most ? d->e[least].k : NULL;
        if (k && (most > FEW_ENTRIES || d->own) && k->len == key->len && v2_same(k->p, key->p, k->len)) return;
    } else if (v->t == T_NULL)
        return;
    fprintf(stderr, "v2: internal error: %s: %s of another make than the build found (%zu, %zu)\n", at, v2_a_type_name(*v), least, most);
    abort();
}
#endif

Frame *v2_frame(const Layout *l, Frame *parent) {
    int n = l->n;
    Frame *f = v2_obj_new(FRAME_SIZE(n), T_FRAME);
    f->l = l;
    f->parent = parent;
    if (parent) parent->h.rc++;
    for (int i = 0; i < n; i++) f->s[i] = (V){.t = T_EMPTY};
    return f;
}

static void empty(V *slot) {
    V old = *slot;
    *slot = (V){.t = T_EMPTY};
    v2_dec(old);
}

/* Whether the slot has a function made over f that nothing else holds. */
static int own(Frame *f, V *slot) { return slot->t == T_FUNC && slot->o->rc == 1 && ((Func *)slot->o)->env == f; }

/* A scope ends (5.6): a frame something else still holds (a closure) keeps only the slots a
 * function made in the scope uses, cleared in slot order; then the scope's own reference goes.
 * When only functions in its own slots hold it, they go with it; any other is the collector's (gc.c). */
void v2_leave(Frame *f) {
    if (f->h.rc > 1 && f->l->module < 0) {
        uint32_t inner = 0;
        for (int i = 0; i < f->l->n; i++) {
            if (f->l->kept[i]) inner += own(f, &f->s[i]);
            else if (f->s[i].t != T_EMPTY) empty(&f->s[i]);
        }
        if (f->h.rc > inner + 1) {
            if (!f->h.gc) v2_mark(&f->h);
        } else {
            for (int i = 0; i < f->l->n; i++)
                if (own(f, &f->s[i])) empty(&f->s[i]);
        }
    }
    v2_decref_obj(&f->h);
}

static int name_is(Str *a, Str *b) { return a == b || (a->len == b->len && memcmp(a->p, b->p, a->len) == 0); }

/* Where `name` is declared by now in f itself: its slot, or -1. */
static int position(Frame *f, Str *name) {
    for (int i = 0; i < f->l->n; i++)
        if (name_is(f->l->names[i], name)) return f->s[i].t == T_EMPTY ? -1 : i;
    return -1;
}

/* `name` as the frames from env up have it by now: 1 with its value in *out (borrowed), else 0. */
int v2_find(Frame *env, const char *name, size_t n, V *out) {
    for (Frame *f = env; f; f = f->parent) {
        for (int i = 0; i < f->l->n; i++) {
            if (f->s[i].t == T_EMPTY || f->l->names[i]->len != n || memcmp(f->l->names[i]->p, name, n)) continue;
            v2_put(out, f->s[i]);
            return 1;
        }
    }
    return 0;
}

int v2_lookup(Frame *env, int name, V *out) {
    Str *n = v2_prog->names[name].name;
    for (Frame *f = env; f; f = f->parent) {
        int i = position(f, n);
        if (i >= 0) {
            v2_put(out, f->s[i]);
            v2_inc(*out);
            return 0;
        }
    }
    v2_not_declared(env, name, 0);
    return v2_raise(v2_prog->names[name].site);
}

int v2_assign_name(Frame *env, V *v, int name) {
    Str *n = v2_prog->names[name].name;
    int site = v2_prog->names[name].site;
    for (Frame *f = env; f; f = f->parent) {
        int i = position(f, n);
        if (i < 0) continue;
        if (!f->parent) {
            v2_rel(v);
            return v2_fail_at(site, "TypeError", "cannot assign to builtin '%s' — shadow it with let", n->p);
        }
        if (f->s[i].konst) {
            v2_rel(v);
            return v2_fail_at(site, "TypeError", "cannot assign to constant '%s'", n->p);
        }
        V old = f->s[i];
        f->s[i] = *v;
        f->s[i].konst = 0;
        v->t = T_NULL;
        v2_dec(old);
        return 0;
    }
    v2_rel(v);
    v2_not_declared(env, name, 1);
    return v2_raise(site);
}

int v2_assign(Frame *env, Frame *at, uint32_t i, V *v, int name) {
    V *slot = &at->s[i];
    if (slot->t == T_EMPTY) return v2_assign_name(env, v, name);
    if (slot->konst) {
        v2_rel(v);
        return v2_fail_at(v2_prog->names[name].site, "TypeError", "cannot assign to constant '%s'", v2_prog->names[name].name->p);
    }
    V old = *slot;
    *slot = *v;
    slot->konst = 0;
    v->t = T_NULL;
    v2_dec(old);
    return 0;
}

typedef struct Names {
    const char **p;
    int n, cap;
} Names;

static void names_add(Names *ns, const char *s) {
    if (ns->n == ns->cap) {
        ns->cap = ns->cap ? ns->cap * 2 : 32;
        ns->p = v2_realloc(ns->p, (size_t)ns->cap * sizeof(char *));
    }
    ns->p[ns->n++] = s;
}

static int names_has(Names *ns, const char *s) {
    for (int i = 0; i < ns->n; i++)
        if (!strcmp(ns->p[i], s)) return 1;
    return 0;
}

/* The NameError's message for a name no frame has (5.6, 5.9), into v2_err (not placed). */
int v2_not_declared(Frame *env, int name, int assigning) {
    const NameSite *ns = &v2_prog->names[name];
    const char *n = ns->name->p;
    /* Declared, but further on: no did-you-mean, as it isn't a typo. */
    for (Frame *f = env; f; f = f->parent) {
        int found = 0;
        for (int i = 0; i < f->l->n && !found; i++) found = name_is(f->l->names[i], ns->name);
        if (!found) continue;
        if (f->l->module >= 0) {
            const FileInfo *fi = &v2_prog->files[f->l->module];
            for (int k = 0; k < fi->ntop; k++)
                if (!strcmp(fi->top[k].name->p, n)) return v2_fail("NameError", "'%s' is used before its %s on line %d", n, fi->top[k].how, fi->top[k].line);
            break;
        }
        return v2_fail("NameError", "'%s' is used before it is declared: its declaration comes later", n);
    }
    /* Declared inside a loop, an if or a function, and used outside it. */
    if (ns->inside) return v2_fail("NameError", "%s", ns->inside);
    if (ns->habit) return v2_fail("NameError", "'%s' is not declared — %s", n, ns->habit);
#ifdef V2_CARRIED
    if (ns->import && !assigning) return v2_fail("NameError", "'%s' is not declared — %s", n, ns->import);
#endif
    Names own = {0}, builtins = {0}, cands = {0};
    for (Frame *f = env; f; f = f->parent) {
        for (int i = 0; i < f->l->n; i++) {
            if (f->s[i].t == T_EMPTY) continue;
            names_add(f->parent ? &own : &builtins, f->l->names[i]->p);
        }
    }
    if (assigning) builtins.n = 0;
    const FileInfo *fi = &v2_prog->files[v2_prog->sites[ns->site].file];
    for (int i = 0; i < own.n; i++) names_add(&cands, own.p[i]);
    int later_from = cands.n;
    for (int k = 0; k < fi->ntop; k++) {
        const char *t = fi->top[k].name->p;
        if (!names_has(&own, t) && !names_has(&builtins, t)) names_add(&cands, t);
    }
    int later_to = cands.n;
    for (int i = 0; i < builtins.n; i++) names_add(&cands, builtins.p[i]);
    const char *near = v2_did_you_mean(n, cands.p, cands.n);
    int r;
    const Top *later = NULL;
    if (near) {
        for (int i = later_from; i < later_to && !later; i++) {
            if (cands.p[i] != near) continue;
            for (int k = 0; k < fi->ntop; k++)
                if (fi->top[k].name->p == near) later = &fi->top[k];
        }
    }
    if (later) r = v2_fail("NameError", "'%s' is not declared — did you mean '%s'? (its %s is on line %d, further on)", n, near, later->how, later->line);
    else if (near && !assigning) r = v2_fail("NameError", "'%s' is not declared — did you mean '%s'?", n, near);
    else if (near) r = v2_fail("NameError", "'%s' is not declared — did you mean '%s'? (or declare it with let)", n, near);
    else if (!assigning) r = v2_fail("NameError", "'%s' is not declared", n);
    else r = v2_fail("NameError", "'%s' is not declared — declare it with let", n);
    free(own.p);
    free(builtins.p);
    free(cands.p);
    return r;
}
