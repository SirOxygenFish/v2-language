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
    for (size_t i = 0; l && i < l->len && i < 100; i++) bad |= !(items >> v2_it(l, i).t & 1);
    if (!bad) return;
    fprintf(stderr, "v2: internal error: %s: %s value, which the build ruled out (%x, %x)\n", at, v2_a_type_name(*v), kinds, items);
    abort();
}

void v2_fits(int form, int got) {
    if (form == got) return;
    fprintf(stderr, "v2: internal error: a list of the form %d gets something of %d\n", form, got);
    abort();
}

void v2_fixed(const V *v, size_t least, size_t most, const Str *key, const char *at) {
    if (v->t == T_LIST) {
        List *l = (List *)v->o;
        const void *own = OWN_ITEMS(l);
        if (!key && l->len >= least && l->len <= most && (most * v2_width(l->h.form) > OWN_BYTES || (l->h.form ? V2_NUMS(l) : l->items) == own)) return;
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

/* The slot f itself has for `name` (T_EMPTY: not declared yet), or NULL. */
V *v2_slot_named(Frame *f, const char *name, size_t n) {
    for (int i = 0; i < f->l->n; i++)
        if (f->l->names[i]->len == n && !memcmp(f->l->names[i]->p, name, n)) return &f->s[i];
    return NULL;
}

/* `name` as the frames from *f up have it by now, *f then the one that has it; or NULL. */
V *v2_find(Frame **f, const char *name, size_t n) {
    for (; *f; *f = (*f)->parent) {
        V *s = v2_slot_named(*f, name, n);
        if (s && s->t != T_EMPTY) return s;
    }
    return NULL;
}

int v2_lookup(Frame *env, int name, int assigning, V *out) {
    const NameSite *ns = &v2_prog->names[name];
    Frame *f = env;
    V *s = v2_find(&f, ns->name->p, ns->name->len);
    if (s) {
        v2_copy(s, out);
        return 0;
    }
    v2_not_declared(env, name, assigning);
    return v2_raise(ns->site);
}

int v2_assign_name(Frame *env, V *v, int name) {
    const NameSite *ns = &v2_prog->names[name];
    Frame *f = env;
    V *s = v2_find(&f, ns->name->p, ns->name->len);
    if (s && f->parent && !v2_rset(s, v)) return 0;
    v2_rel(v);
    if (!s) v2_not_declared(env, name, 1);
    else if (f->parent) v2_fail("TypeError", "cannot assign to constant '%s'", ns->name->p);
    else v2_fail("TypeError", "cannot assign to builtin '%s' — shadow it with let", ns->name->p);
    return v2_raise(ns->site);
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

/* The one of V2's words that `n` is with two neighbouring letters swapped (`ture`), or NULL. */
static const char *swapped_word(const char *n) {
    static const char *const WORDS[] = {"true", "false", "null", "return"};
    for (int i = 0; i < 4; i++) {
        const char *a = n, *w = WORDS[i];
        while (*a && *a == *w) a++, w++;
        if (*a && *w && a[0] == w[1] && a[1] == w[0] && !strcmp(a + 2, w + 2)) return WORDS[i];
    }
    return NULL;
}

/* The NameError's message for a name no frame has (5.6, 5.9), into v2_err (not placed). */
int v2_not_declared(Frame *env, int name, int assigning) {
    const NameSite *ns = &v2_prog->names[name];
    const char *n = ns->name->p;
    /* Declared, but further on: no did-you-mean, as it isn't a typo. */
    for (Frame *f = env; f; f = f->parent) {
        if (!v2_slot_named(f, n, ns->name->len)) continue;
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
    const char *word = assigning ? NULL : swapped_word(n);
    if (word) names_add(&cands, word);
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
