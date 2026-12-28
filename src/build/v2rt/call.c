/* Calls: closures, the binder, the call stack and methods (INTERNALS 5.5, 5.7, 5.11). */
#include "v2rt.h"

#include <strings.h>

#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>

CallRec *v2_calls;
int v2_ncalls, v2_calls_max;
uintptr_t v2_stack_low;
static int calls_cap;

V v2_closure(const V2Fn *fn, Frame *env) {
    Func *f = v2_obj_new(sizeof(Func), T_FUNC);
    f->fn = fn;
    f->env = env;
    f->bi = NULL;
    env->h.rc++;
    return v2_obj(T_FUNC, f);
}

void v2_hoist(Frame *env, V *slot, const V2Fn *fn) {
    V c = v2_closure(fn, env);
    v2_decl(slot, &c, 0);
}

/* The stack for a recursion limit (INTERNALS 1.3), as main.rs's. */
size_t v2_stack_for(int max_calls) {
    return (size_t)(max_calls <= 10000 ? 256 : max_calls <= 40000 ? 1024 : 4096) << 20;
}

#define TOO_DEEP "a function that calls itself needs a case where it stops; to go deeper on purpose, use a loop"

/* A call past the recursion limit, or else past the stack guard (5.9). */
__attribute__((cold, noinline)) static int too_deep(int max, int site) {
    struct rlimit as;
    if (v2_ncalls >= max)
        v2_fail_hint("RecursionError", max < 1000000 ? TOO_DEEP ", or raise recursion_limit in v2.toml (DOCS 14)" : TOO_DEEP, "maximum call depth (%d) exceeded", max);
    else if (getrlimit(RLIMIT_AS, &as) == 0 && as.rlim_cur / 4 < v2_stack_for(max))
        v2_fail_hint("RecursionError", TOO_DEEP, "maximum call depth exceeded at %d calls deep: a memory limit for this shell (ulimit -v) left V2 a smaller stack", v2_ncalls);
    else
        v2_fail_hint("RecursionError", TOO_DEEP, "maximum call depth exceeded at %d calls deep: V2's stack of %zu MB is full", v2_ncalls, v2_stack_size >> 20);
    return v2_raise(site);
}

int v2_enter(Str *name, int site) {
    int max = v2_prog->max_calls;
    /* The stack guard (5.9): deep calls of big functions stop before the thread's stack does. */
    if (v2_ncalls >= max || V2_STACK_LOW) return too_deep(max, site);
    if (v2_ncalls == calls_cap) {
        calls_cap = calls_cap ? calls_cap * 2 : 256;
        v2_calls = v2_realloc(v2_calls, (size_t)calls_cap * sizeof(CallRec));
        v2_calls_max = calls_cap < max ? calls_cap : max;
    }
    v2_calls[v2_ncalls++] = (CallRec){name, site};
    return 0;
}

/* Typed code's room (INTERNALS 23.2): the calls it may make before 5.9's limit, or the stack
 * guard, would stop the general code, whose calls take at most `bound` bytes of stack each. */
int64_t v2_typed_room(int64_t bound) {
    int64_t d = v2_prog->max_calls - v2_ncalls;
    if (v2_stack_low) {
        int64_t room = V2_STACK_LOW ? 0 : (int64_t)((uintptr_t)__builtin_frame_address(0) - v2_stack_low) / bound;
        if (room < d) d = room;
    }
    return d;
}

#ifdef V2_DEBUG
void v2_known(const V *f, const V2Fn *fn, const Frame *env) {
    if (f->t == T_FUNC && ((Func *)f->o)->fn == fn && ((Func *)f->o)->env == env) return;
    fprintf(stderr, "v2: internal error: a function's name holds something else\n");
    abort();
}

void v2_lent(const V *a, const V *from) {
    if (a->t == from->t && a->i == from->i) return;
    fprintf(stderr, "v2: internal error: an argument, or what it was lent from, changed during the call\n");
    abort();
}
#endif

int v2_framed(const V2Fn *fn, Frame *env, V *a, V *out) {
    Frame *f = v2_frame(fn->layout, env);
    for (int i = 0; i < fn->np; i++) {
        v2_put(&f->s[i], a[i]);
        a[i].t = T_NULL;
    }
    int r = fn->body(f, out);
    v2_leave(f);
    return r;
}

/* -- the binder (5.7) --------------------------------------------------------------------------- */

typedef struct BParam {
    const char *name;
    int has_default, rest;
} BParam;

static void quoted_list(Buf *b, const char **names, int n) {
    for (int i = 0; i < n; i++) {
        if (i > 0) v2_buf_str(b, i == n - 1 ? " and " : ", ");
        v2_buf_fmt(b, "'%s'", names[i]);
    }
}

static void release(V *v, int n) {
    for (int i = 0; i < n; i++) v2_rel(&v[i]);
}

/* Bind: bound[i] is the value of parameter i, T_EMPTY when a default is to fill it; the rest
 * parameter's is a list. Consumes pos and named. */
static int bind(const char *fname, const BParam *ps, int np, V *pos, int n, V *named, Str *const *names, int nn, V *bound) {
    int rest = -1;
    for (int i = 0; i < np; i++)
        if (ps[i].rest) rest = i;
    int before = rest >= 0 ? rest : np;
    for (int i = 0; i < np; i++) bound[i] = (V){.t = T_EMPTY};
    List *items = rest >= 0 ? v2_list_new(0) : NULL;
    int r = 0;
    for (int i = 0; i < n; i++) {
        if (i < before) {
            v2_put(&bound[i], pos[i]);
        } else if (items) {
            v2_list_add(items, pos[i]);
        } else {
            r = v2_fail("ArityError", "%s() takes %d positional argument%s but %d %s given", fname, before, before == 1 ? "" : "s", n, n == 1 ? "was" : "were");
            release(pos + i, n - i);
            release(named, nn);
            goto out;
        }
        pos[i].t = T_NULL;
    }
    for (int k = 0; k < nn; k++) {
        const char *name = names[k]->p;
        int at = -1;
        for (int i = 0; i < np && at < 0; i++)
            if (ps[i].name == name || !strcmp(ps[i].name, name)) at = i;
        if (at < 0) {
            const char **open = v2_alloc((size_t)(np + 1) * sizeof(char *));
            int no = 0;
            for (int i = 0; i < np; i++)
                if (!ps[i].rest && bound[i].t == T_EMPTY) open[no++] = ps[i].name;
            const char *s = v2_did_you_mean(name, open, no);
            if (s) r = v2_fail("ArityError", "%s() got an unexpected argument '%s' — did you mean '%s'?", fname, name, s);
            else r = v2_fail("ArityError", "%s() got an unexpected argument '%s'", fname, name);
            free(open);
        } else if (ps[at].rest) {
            r = v2_fail("ArityError", "%s() cannot take rest parameter '%s' by name", fname, name);
        } else if (bound[at].t != T_EMPTY) {
            r = v2_fail("ArityError", "%s() got multiple values for argument '%s'", fname, name);
        } else {
            v2_put(&bound[at], named[k]);
            named[k].t = T_NULL;
            continue;
        }
        release(named + k, nn - k);
        goto out;
    }
    {
        int nm = 0;
        for (int i = 0; i < np; i++) nm += !ps[i].rest && !ps[i].has_default && bound[i].t == T_EMPTY;
        if (nm) {
            const char **missing = v2_alloc((size_t)nm * sizeof(char *));
            for (int i = 0, k = 0; i < np; i++)
                if (!ps[i].rest && !ps[i].has_default && bound[i].t == T_EMPTY) missing[k++] = ps[i].name;
            Buf b = {0};
            v2_buf_fmt(&b, "%s() missing required argument%s ", fname, nm == 1 ? "" : "s");
            quoted_list(&b, missing, nm);
            r = v2_fail("ArityError", "%s", b.p);
            free(b.p);
            free(missing);
        }
    }
out:
    if (r) {
        release(bound, np);
        if (items) v2_decref_obj(&items->h);
        return 1;
    }
    if (rest >= 0) bound[rest] = v2_obj(T_LIST, items);
    return 0;
}

/* Builtins and methods have at most this many parameters (the interpreter's tables: 4 today). */
#define MAX_PARAMS 16

/* The common call: arguments by position only, none missing or too many. False: nothing done, and
 * bind_spec does it, with its errors. */
static int bind_plain(const Param *ps, int np, V *pos, int n, int nn, V *a) {
    if (nn || np > MAX_PARAMS) return 0;
    int by_place = np; /* the parameters before `...rest`, which positions fill */
    for (int i = 0; i < np; i++) {
        if (ps[i].rest) by_place = i;
        else if (i >= (n < by_place ? n : by_place) && !ps[i].has_def) return 0;
    }
    if (by_place == np && n > np) return 0;
    for (int i = 0; i < np; i++) {
        if (i < n && i < by_place) {
            v2_put(&a[i], pos[i]);
            pos[i].t = T_NULL;
        } else if (i == by_place) {
            List *rest = v2_list_new(n > i ? (size_t)(n - i) : 0);
            for (int k = i; k < n; k++) {
                v2_put(&rest->items[rest->len++], pos[k]);
                pos[k].t = T_NULL;
            }
            v2_put(&a[i], v2_obj(T_LIST, rest));
        } else {
            v2_put(&a[i], ps[i].def);
            v2_inc(a[i]);
        }
    }
    return 1;
}

/* A builtin's or a method's arguments: every parameter gets a value, defaults filled in. */
static int bind_spec(const char *fname, const Param *ps, int np, V *pos, int n, V *named, Str *const *names, int nn, V *a) {
    if (bind_plain(ps, np, pos, n, nn, a)) return 0;
    /* `error("my error")`: a message without a type (3.9). */
    if (np == 3 && n == 1 && pos[0].t == T_STR && (!nn || (nn == 1 && !strcmp(names[0]->p, "data"))) && !strcmp(fname, "error")) {
        Str *text = (Str *)pos[0].o;
        Buf m = {0};
        v2_buf_str(&m, "error() needs a type and a message, as in error(\"ValueError\", ");
        v2_quoted(&m, text->p, text->len);
        v2_buf_str(&m, "); throw ");
        v2_quoted(&m, text->p, text->len);
        v2_buf_str(&m, " throws a plain Error");
        release(pos, n);
        release(named, nn);
        return v2_fail_str("ArityError", v2_buf_take(&m));
    }
    BParam bp[MAX_PARAMS];
    if (np > MAX_PARAMS) abort();
    for (int i = 0; i < np; i++) bp[i] = (BParam){ps[i].name->p, ps[i].has_def, ps[i].rest};
    if (bind(fname, bp, np, pos, n, named, names, nn, a)) return 1;
    for (int i = 0; i < np; i++) {
        if (a[i].t == T_EMPTY) {
            a[i] = ps[i].has_def ? ps[i].def : V2_NULLV;
            v2_inc(a[i]);
        }
    }
    return 0;
}

/* A call's one argument, by position or as `encoding:`, is "utf-8" or "utf8" in any case. */
static int names_utf8(V *pos, int n, V *named, Str *const *names, int nn) {
    V *only = n == 1 && nn == 0 ? &pos[0] : n == 0 && nn == 1 && !strcmp(names[0]->p, "encoding") ? &named[0] : NULL;
    if (!only || only->t != T_STR) return 0;
    Str *s = (Str *)only->o;
    return (s->len == 5 && !strcasecmp(s->p, "utf-8")) || (s->len == 4 && !strcasecmp(s->p, "utf8"));
}

/* b.decode("latin-1"), s.encode(encoding: "cp1254"), bytes that aren't UTF-8: V2's own read and
 * write UTF-8 only, a block any encoding (5.4). The hint of the ArityError or ValueError. */
static void utf8_only(const char *method, int utf8) {
    if (!v2_err || (strcmp(v2_err->kind->p, "ArityError") && strcmp(v2_err->kind->p, "ValueError"))) return;
    if (!strcmp(method, "bytes.decode"))
        v2_set_hint(utf8 ? "V2's decode() reads UTF-8: write b.decode()"
                         : "V2's decode() reads UTF-8 only: for another encoding, decode in a block, as in @py(b) { b.decode(\"cp1254\") }");
    else if (!strcmp(method, "str.encode"))
        v2_set_hint(utf8 ? "V2's encode() writes UTF-8: write s.encode()"
                         : "V2's encode() writes UTF-8 only: for another encoding, encode in a block, as in @py(s) { s.encode(\"cp1254\") }");
}

static int call_builtin(const Builtin *bi, V *pos, int n, V *named, Str *const *names, int nn, int site, V *out) {
    V a[MAX_PARAMS];
    if (nn && !strcmp(bi->name->p, "range")) {
        release(pos, n);
        release(named, nn);
        return v2_fail_at(site, "ArityError", "%s() takes positional arguments only", bi->name->p);
    }
    if (bind_spec(bi->name->p, bi->p, bi->np, pos, n, named, names, nn, a)) {
        /* `exec(argv, env: …)`, `exec(argv, cwd: …)`: what to do instead (5.10). */
        const char *g = nn ? names[0]->p : "";
        if (!strcmp(bi->name->p, "exec") && v2_err && !strcmp(v2_err->kind->p, "ArityError") &&
            (!strcmp(g, "env") || !strcmp(g, "cwd") || !strcmp(g, "dir") || !strcmp(g, "environment")))
            v2_set_hint("exec takes argv and input only: for a variable or another folder, start a shell, as in exec([\"sh\", "
                        "\"-c\", \"cd web && NODE_ENV=production npm run build\"])");
        return v2_raise(site);
    }
    int r = bi->f(a, site, out);
    release(a, bi->np);
    return r ? v2_raise(site) : 0;
}

/* A closure's call (5.7 steps 1-5). */
static int call_closure(Func *f, V *pos, int n, V *named, Str *const *names, int nn, int site, V *out) {
    const V2Fn *fn = f->fn;
    V bound[64];
    V *b = fn->np + 1 <= 64 ? bound : v2_alloc((size_t)(fn->np + 1) * sizeof(V));
    int all = fn->np + (fn->rest_name != NULL);
    int plain = nn == 0 && !fn->rest_name && n <= fn->np;
    for (int i = n; plain && i < fn->np; i++) plain = fn->hasdef[i];
    if (plain) {
        for (int i = 0; i < fn->np; i++) v2_put(&b[i], i < n ? pos[i] : (V){.t = T_EMPTY});
        for (int i = 0; i < n; i++) pos[i].t = T_NULL;
    } else {
        BParam bp[64];
        BParam *ps = all <= 64 ? bp : v2_alloc((size_t)all * sizeof(BParam));
        for (int i = 0; i < fn->np; i++) ps[i] = (BParam){fn->pnames[i]->p, fn->hasdef[i], 0};
        if (fn->rest_name) ps[fn->np] = (BParam){fn->rest_name->p, 0, 1};
        int r = bind(fn->name->p, ps, all, pos, n, named, names, nn, b);
        if (ps != bp) free(ps);
        if (r) {
            if (b != bound) free(b);
            return v2_raise(site);
        }
    }
    if (v2_enter(fn->name, site)) {
        release(b, all);
        if (b != bound) free(b);
        return 1;
    }
    Frame *fr = v2_frame(fn->layout, f->env);
    int r = 0;
    for (int i = 0; i < fn->np; i++) {
        if (b[i].t == T_EMPTY) {
            V d;
            if (fn->dflt(i, fr, &d)) {
                r = 1;
                release(b + i + 1, all - i - 1);
                break;
            }
            v2_decl(&fr->s[i], &d, 0);
        } else {
            v2_decl(&fr->s[i], &b[i], 0);
        }
    }
    if (!r && fn->rest_name) v2_decl(&fr->s[fn->np], &b[fn->np], 0);
    if (b != bound) free(b);
    V res = V2_NULLV;
    if (!r) r = fn->body(fr, &res);
    v2_leave(fr);
    if (v2_left(r)) return 1;
    v2_put(out, res);
    return 0;
}

static int call_values(V *callee, V *pos, int n, V *named, Str *const *names, int nn, int site, V *out) {
    if (callee->t != T_FUNC && !V2_FOREIGN(*callee)) {
        release(pos, n);
        release(named, nn);
        v2_fail("TypeError", "'%s' is not callable", v2_type_name(*callee));
        v2_rel(callee);
        return v2_raise(site);
    }
    /* (Foreign: a function of a block, or a handle, a callable object of its language: 11.6.) */
    Func *f = (Func *)callee->o;
    V res = V2_NULLV;
    int r = V2_FOREIGN(*callee) ? v2_foreign_call(*callee, NULL, pos, n, named, names, nn, site, &res)
            : f->bi             ? call_builtin(f->bi, pos, n, named, names, nn, site, &res)
                                : call_closure(f, pos, n, named, names, nn, site, &res);
    v2_rel(callee);
    if (r) return 1;
    v2_put(out, res);
    return 0;
}

/* Builtin k, given its arguments by position: all of its parameters in place, two numbers to max or
 * min without a list of them, the rest as any call. */
int v2_call_builtin(int k, V *args, int n, int site, V *out) {
    const Builtin *bi = &v2_prog->builtins[k];
    V res = V2_NULLV;
    if (n == bi->np && !bi->rest) {
        int r = bi->f(args, site, &res);
        release(args, n);
        if (r) return v2_raise(site);
    } else if (call_builtin(bi, args, n, NULL, NULL, 0, site, &res)) {
        return 1;
    }
    v2_put(out, res);
    return 0;
}

/* v2_call of a function that makes no frame, given fewer arguments than it has parameters or some
 * by name: each put where it belongs, as `bind` does. -1, with nothing done, when a default isn't
 * a literal or the call is wrong: `bind` has the texts of the errors. */
static __attribute__((noinline)) int call_placed(V *c, int n, int nn, Str *const *names, int site, V *out) {
    Func *f = (Func *)c->o;
    const V2Fn *fn = f->fn;
    int np = fn->np, from[MAX_PARAMS];
    V a[MAX_PARAMS];
    if (np > MAX_PARAMS || n > np) return -1;
    for (int i = 0; i < np; i++) from[i] = i < n ? 1 + i : 0;
    for (int k = 0; k < nn; k++) {
        int at = n;
        while (at < np && fn->pnames[at] != names[k]) at++;
        if (at == np || from[at]) return -1;
        from[at] = 1 + n + k;
    }
    for (int i = n; i < np; i++)
        if (!from[i] && fn->hasdef[i] != 2) return -1;
    if (v2_enter(fn->name, site)) {
        release(c, 1 + n + nn);
        return 1;
    }
    for (int i = 0; i < np; i++) {
        if (from[i]) {
            v2_put(&a[i], c[from[i]]);
            c[from[i]].t = T_NULL;
        } else {
            fn->dflt(i, NULL, &a[i]);
        }
    }
    V res = V2_NULLV;
    int r = v2_left(fn->direct(f->env, a, &res));
    release(a, np);
    v2_rel(c);
    if (r) return 1;
    v2_put(out, res);
    return 0;
}

int v2_call(V *c, int n, int nn, Str *const *names, int site, V *out) {
    /* The usual call: a closure given exactly its positional parameters, each straight into its
     * slot, as the walker's direct_call binds them (5.7). */
    if (c->t == T_FUNC) {
        Func *f = (Func *)c->o;
        const V2Fn *fn = f->fn;
        if (fn && fn->np == n && nn == 0 && !fn->rest_name) {
            if (v2_enter_in(fn->name, site)) {
                release(c, 1 + n);
                return 1;
            }
            c->t = T_NULL; /* (out may be c: f is held here) */
            int r = v2_left(fn->direct ? fn->direct(f->env, c + 1, out) : v2_framed(fn, f->env, c + 1, out));
            release(c + 1, n);
            v2_decref_obj(&f->h);
            return r;
        }
        int r = fn && fn->direct && !fn->rest_name ? call_placed(c, n, nn, names, site, out) : -1;
        if (r >= 0) return r;
    }
    return call_values(c, c + 1, n, c + 1 + n, names, nn, site, out);
}

int v2_spread(V *list, V *x, int site) {
    if (x->t != T_LIST) {
        if (x->t == T_DICT)
            v2_fail_hint("TypeError", "V2 has no ** for named arguments: write them by name, or call it in a block, as in @py(f, opts) { f(**opts) }",
                         "spread argument must be a list, got dict");
        else v2_fail("TypeError", "spread argument must be a list, got %s", v2_type_name(*x));
        v2_rel(x);
        return v2_raise(site);
    }
    List *from = (List *)x->o, *to = (List *)list->o;
    for (size_t i = 0; i < from->len; i++) {
        V item = v2_it(from, i);
        v2_inc(item);
        v2_list_add(to, item);
    }
    v2_rel(x);
    return 0;
}

/* The items of two lists, both consumed, as one array: args' from [1] on, then named's. */
static V *flat(V *args, V *named, int *n, int *nn) {
    List *a = (List *)args->o, *b = (List *)named->o;
    *n = (int)a->len;
    *nn = (int)b->len;
    V *v = v2_alloc((a->len + b->len + 1) * sizeof(V));
    memcpy(v + 1, a->items, a->len * sizeof(V));
    memcpy(v + 1 + a->len, b->items, b->len * sizeof(V));
    a->len = b->len = 0;
    v2_rel(args);
    v2_rel(named);
    return v;
}

/* callee, a list of the positional arguments, a list of the named ones' values (names: theirs) */
int v2_call_lists(V *callee, V *args, V *named, Str *const *names, int site, V *out) {
    int n, nn;
    V *v = flat(args, named, &n, &nn);
    int r = call_values(callee, v + 1, n, v + 1 + n, names, nn, site, out);
    free(v);
    return r;
}

/* `let str = ""`, then `str(i)`: the variable hides the builtin (5.7). Borrows f. */
int v2_hidden_builtin(V *f, int name, int site) {
    if (f->t == T_FUNC || V2_FOREIGN(*f)) return 0;
    const char *n = v2_prog->names[name].name->p;
    Buf h = {0};
    v2_buf_fmt(&h, "a variable named '%s' hides V2's %s(): give the variable another name", n, n);
    v2_fail_hint("TypeError", h.p, "'%s' is %s here, not a function", n, v2_a_type_name(*f));
    free(h.p);
    return v2_raise(site);
}

/* -- methods (5.5, 5.11) ------------------------------------------------------------------------- */

const char *v2_habit(V o, const char *n, Buf *own);
int v2_no_member(V o, const char *what, const char *n);

int v2_method_target(V *o, Str *name, int site, int input_hint, V *f, const Method **m) {
    const char *n = name->p;
    *m = NULL;
    /* A function of the runtime: its method is the object's it names, which the runtime reaches
     * before the arguments are evaluated, or the runtime's error for a method of a function (23.6). */
    if (V2_FOREIGN(*o) && ((Foreign *)o->o)->func && v2_follow(o, name, site)) return v2_raise(site);
    /* A handle's method is called in its language, in one round trip (11.3): its name in *f. */
    if (V2_HANDLE(*o)) {
        name->h.rc++;
        *f = v2_str(name);
        return 0;
    }
    if (o->t == T_DICT) {
        V *v = v2_dict_get((Dict *)o->o, name);
        /* A function, or a foreign one got as a value (DOCS 3.6); other handles are data. */
        if (v && (v->t == T_FUNC || (V2_FOREIGN(*v) && ((Foreign *)v->o)->callable))) {
            *f = *v;
            f->konst = 0;
            v2_inc(*f);
            return 0;
        }
    }
    const MTable *t = v2_methods_of(*o);
    if (!t) {
        if (o->t == T_NULL) {
            v2_fail("TypeError", "cannot read '%s' of null (use ?.)", n);
            if (input_hint) v2_set_hint("input() gives null when the input has ended: check it first, as in let line = input(); if line == null { break }");
        } else {
            v2_no_member(*o, "method", n);
        }
        return v2_raise(site);
    }
    for (int i = 0; i < t->n; i++) {
        if (!strcmp(t->m[i].name->p, n)) {
            *m = &t->m[i];
            v2_put(f, V2_NULLV);
            return 0;
        }
    }
    Buf own = {0};
    const V *held = o->t == T_DICT ? v2_dict_get((Dict *)o->o, name) : NULL;
    const char *h = v2_habit(*o, n, &own);
    if (held) {
        v2_fail("TypeError", "'%s' is %s here, not a function", n, v2_a_type_name(*held));
    } else if (h) {
        v2_fail("TypeError", "%s has no method '%s' — %s", v2_type_name(*o), n, h);
    } else {
        int nc = t->n;
        Dict *d = o->t == T_DICT ? (Dict *)o->o : NULL;
        if (d) nc += (int)d->n;
        const char **cands = v2_alloc((size_t)(nc + 1) * sizeof(char *));
        int k = 0;
        if (d)
            for (size_t i = 0; i < d->used; i++)
                if (d->e[i].k) cands[k++] = d->e[i].k->p;
        for (int i = 0; i < t->n; i++) cands[k++] = t->m[i].name->p;
        const char *s = v2_did_you_mean(n, cands, k);
        const char *what = d ? "key or method" : "method";
        if (s) v2_fail("TypeError", "%s has no %s '%s' — did you mean '%s'?", v2_type_name(*o), what, n, s);
        else v2_fail("TypeError", "%s has no %s '%s'", v2_type_name(*o), what, n);
        free(cands);
    }
    free(own.p);
    return v2_raise(site);
}

/* o, then f (the value to call, or null for a method), then the arguments; all consumed. */
int v2_call_method(V *o, V *f, const Method *m, int n, int nn, Str *const *names, int site, V *out) {
    V res = V2_NULLV;
    if (!m) {
        int r = V2_HANDLE(*o) && f->t == T_STR ? v2_foreign_call(*o, (Str *)f->o, f + 1, n, f + 1 + n, names, nn, site, &res)
                                               : v2_call(f, n, nn, names, site, &res);
        v2_rel(f);
        v2_rel(o);
        if (r) return 1;
        v2_put(out, res);
        return 0;
    }
    V *pos = f + 1, *named = f + 1 + n;
    if (m->f == v2m_list_push && nn == 0) {
        List *l = (List *)o->o;
        for (int i = 0; i < n; i++) {
            v2_list_more(l, pos[i]);
            pos[i].t = T_NULL;
        }
        v2_rel(o);
        v2_put(out, V2_NULLV);
        return 0;
    }
    V bound[MAX_PARAMS], *a = n == m->np && !nn && !m->rest ? pos : bound;
    /* The method's full name costs a snprintf, and only bind_spec's errors use it. */
    if (a == bound && !bind_plain(m->p, m->np, pos, n, nn, a)) {
        char fname[96];
        snprintf(fname, sizeof fname, "%s.%s", v2_type_name(*o), m->name->p);
        int utf8 = m->np == 0 && names_utf8(pos, n, named, names, nn);
        if (bind_spec(fname, m->p, m->np, pos, n, named, names, nn, a)) {
            utf8_only(fname, utf8);
            v2_rel(o);
            return v2_raise(site);
        }
    }
    int r = m->f(o, a, site, &res);
    release(a, m->np);
    v2_rel(o);
    if (r) return v2_raise(site);
    v2_put(out, res);
    return 0;
}

int v2_call_method_lists(V *o, V *f, const Method *m, V *args, V *named, Str *const *names, int site, V *out) {
    int n, nn;
    V *v = flat(args, named, &n, &nn);
    v[0] = *f;
    f->t = T_NULL;
    int r = v2_call_method(o, v, m, n, nn, names, site, out);
    free(v);
    return r;
}

int v2_is_builtin(V f, const char *name) {
    return f.t == T_FUNC && ((Func *)f.o)->bi && !strcmp(((Func *)f.o)->bi->name->p, name);
}

/* f(x), a callback's call (map, filter, a sort key): borrows both. */
int v2_call_one(V f, const V *x, int site, V *out) {
    V buf[2];
    v2_put(&buf[1], *x);
    const V2Fn *fn = f.t == T_FUNC ? ((Func *)f.o)->fn : NULL;
    if (fn && fn->direct && fn->np == 1 && !fn->rest_name) {
        if (v2_enter_in(fn->name, site)) return 1;
        if (!fn->keeps) v2_inc(buf[1]);
        int r = v2_left(fn->direct(((Func *)f.o)->env, &buf[1], out));
        if (!fn->keeps) v2_rel(&buf[1]);
        return r;
    }
    v2_inc(buf[1]);
    v2_put(&buf[0], f);
    v2_inc(buf[0]);
    return v2_call(buf, 1, 0, NULL, site, out);
}

/* sleep(0,5): a builtin without a rest parameter given more arguments than it takes (2.4). */
int v2_comma_candidate(V f, int nargs) {
    const Builtin *b = f.t == T_FUNC ? ((Func *)f.o)->bi : NULL;
    return b && !b->rest && nargs > b->np;
}

void v2_comma_hint(int h) {
    if (v2_err && !strcmp(v2_err->kind->p, "ArityError")) v2_set_hint(v2_prog->hints[h]);
}
