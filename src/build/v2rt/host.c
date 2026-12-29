/* A program with blocks, inside the V2 runtime it carries (INTERNALS 23.6): the runtime loads
 * this program as a shared object and calls v2_carried; the program asks it for what its blocks
 * need (V2Host), and it calls the V2 functions blocks were given (V2Prog). Only programs built
 * with V2_CARRIED have this file. */
#include "bytes.h"
#include "v2host.h"

#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

/* The program's tables and each of its files' ids in the runtime, written by the compiler. */
extern const Program *const v2_program;
extern const uint32_t v2_file_ids[];
extern const int v2_nsites;

static const V2Host *host;

/* -- values as bytes ---------------------------------------------------------------------------- */

enum { X_NULL, X_FALSE, X_TRUE, X_INT, X_FLOAT, X_STR, X_BYTES, X_LIST, X_DICT, X_ERROR, X_FN, X_HOST, X_REF, X_PLACED, X_WROTE, X_SAME, X_KEPT };

/* The deepest a value crosses: below it a list or dict goes as null. Past every limit of where
 * values go (256 levels to a worker, 1000 as JSON), so the run's own error is raised first, and
 * a value nested without end can't use up the stack on either side. */
#define X_DEPTH 1024
enum { HOST_FUNC = 1, HOST_CALLABLE = 2, HOST_NATIVE = 4 };

/* A list's head: its items follow. id 0: one made here, which nothing refers to. */
static void put_list(Buf *b, void *id, size_t n) {
    put_u8(b, X_LIST);
    put_u64(b, (uint64_t)(uintptr_t)id);
    put_u64(b, n);
}

/* The lists and dicts being written, outermost first: one met again inside itself goes as a
 * reference, so the runtime gets a value that holds itself (its 10.5 message is the run's). */
static void put_value(Buf *b, V v, Objs *open);

/* The lists and dicts a native call was given, each with a reference for the call: what its
 * answer names by `X_SAME` is one of these, or nothing (`v2_foreign_call`, 12.2). */
static Objs *recording; /* while a call's arguments are written */
static Objs *answering; /* while its answer is read */

static void sent_add(Obj *o) {
    if (!recording) return;
    o->rc++;
    v2_objs_push(recording, o);
}

static void put_error(Buf *b, Err *e, Objs *open) {
    /* The runtime's own error goes back as itself: with the place and frames it got here, when
     * it had none of its own and a throw placed it (v2_place). */
    if (e->x && e->x->id && e->site >= 0) {
        const Site *s = &v2_prog->sites[e->site];
        put_u8(b, X_PLACED);
        put_u64(b, e->x->id);
        put_u32(b, v2_file_ids[s->file]);
        put_u32(b, (uint32_t)s->line);
        put_u32(b, (uint32_t)s->col);
        put_u32(b, (uint32_t)e->ntrace);
        for (int i = 0; i < e->ntrace; i++) {
            Buf t = {0};
            v2_frame_text(&t, e->trace[i]);
            put_text(b, t.p, t.len);
            free(t.p);
        }
        return;
    }
    if (e->x && e->x->id) {
        put_u8(b, X_HOST);
        put_u64(b, e->x->id);
        put_u8(b, 0);
        put_text(b, "", 0);
        put_text(b, "", 0);
        put_u8(b, 0);
        return;
    }
    put_u8(b, X_ERROR);
    put_str(b, e->kind);
    put_str(b, e->msg);
    put_value(b, e->data, open);
    put_value(b, e->cause, open);
    put_opt(b, e->hint);
    put_opt(b, e->detail);
    put_opt(b, NULL);
    put_opt(b, NULL);
    if (e->site < 0) {
        put_u8(b, 0);
        put_u8(b, 0);
    } else {
        const Site *s = &v2_prog->sites[e->site];
        put_u8(b, 1);
        put_u32(b, v2_file_ids[s->file]);
        put_u32(b, (uint32_t)s->line);
        put_u32(b, (uint32_t)s->col);
        put_text(b, "", 0);
        put_text(b, "", 0);
        put_u32(b, 0);
        put_u8(b, 1);
        put_u32(b, (uint32_t)e->ntrace);
        for (int i = 0; i < e->ntrace; i++) {
            Buf t = {0};
            v2_frame_text(&t, e->trace[i]);
            put_text(b, t.p, t.len);
            free(t.p);
        }
    }
    put_u64(b, 0);
}

static void put_value(Buf *b, V v, Objs *open) {
    switch (v.t) {
    case T_NULL: put_u8(b, X_NULL); return;
    case T_BOOL: put_u8(b, v.i ? X_TRUE : X_FALSE); return;
    case T_INT:
        put_u8(b, X_INT);
        put_u64(b, (uint64_t)v.i);
        return;
    case T_FLOAT: {
        uint64_t bits;
        memcpy(&bits, &v.f, 8);
        put_u8(b, X_FLOAT);
        put_u64(b, bits);
        return;
    }
    case T_STR:
        put_u8(b, X_STR);
        put_str(b, (Str *)v.o);
        return;
    case T_BYTES:
        put_u8(b, X_BYTES);
        put_text(b, (const char *)((Bytes *)v.o)->p, ((Bytes *)v.o)->len);
        return;
    case T_LIST:
    case T_DICT: {
        for (size_t i = 0; i < open->n; i++) {
            if (open->p[i] != v.o) continue;
            put_u8(b, X_REF);
            put_u64(b, (uint64_t)(uintptr_t)v.o);
            return;
        }
        if (open->n >= X_DEPTH) {
            put_u8(b, X_NULL);
            return;
        }
        v2_objs_push(open, v.o);
        sent_add(v.o);
        if (v.t == T_LIST) {
            List *l = (List *)v.o;
            put_list(b, l, l->len);
            for (size_t i = 0; i < l->len; i++) put_value(b, v2_it(l, i), open);
        } else {
            Dict *d = (Dict *)v.o;
            put_u8(b, X_DICT);
            put_u64(b, (uint64_t)(uintptr_t)d);
            put_u64(b, d->n);
            for (size_t i = 0; i < d->used; i++) {
                if (!d->e[i].k) continue;
                put_str(b, d->e[i].k);
                put_value(b, d->e[i].v, open);
            }
        }
        open->n--;
        return;
    }
    case T_FUNC: {
        /* The function stays here: the runtime gets a reference of its own (prog_release gives
         * it back), its name and what it declares (a worker's stub has as many parameters). */
        Func *f = (Func *)v.o;
        f->h.rc++;
        put_u8(b, X_FN);
        put_u64(b, (uint64_t)(uintptr_t)f);
        put_u8(b, f->bi != NULL);
        if (f->bi) {
            put_str(b, f->bi->name);
            put_u32(b, 0);
            put_opt(b, NULL);
            return;
        }
        const V2Fn *fn = f->fn;
        put_str(b, fn->name);
        put_u32(b, (uint32_t)fn->np);
        for (int i = 0; i < fn->np; i++) {
            put_str(b, fn->pnames[i]);
            put_u8(b, fn->hasdef[i] != 0);
        }
        put_opt(b, fn->rest_name);
        return;
    }
    case T_FOREIGN: {
        Foreign *f = (Foreign *)v.o;
        put_u8(b, X_HOST);
        put_u64(b, f->id);
        put_u8(b, (f->func ? HOST_FUNC : 0) | (f->callable ? HOST_CALLABLE : 0) | (f->native ? HOST_NATIVE : 0));
        put_str(b, f->tag);
        put_str(b, f->type);
        put_opt(b, f->plain);
        return;
    }
    case T_ERROR: put_error(b, (Err *)v.o, open); return;
    }
    put_u8(b, X_NULL);
}

/* What the runtime sent. A list or dict being read is known by its id while it is open. */
typedef struct Rd {
    const uint8_t *p;
    uint64_t *ids;
    Obj **objs;
    size_t n, cap;
} Rd;

static void rd_skip(Rd *r) {
    uint64_t n = get_u64(&r->p);
    r->p += n;
}

static void rd_open(Rd *r, uint64_t id, Obj *o) {
    if (r->n == r->cap) {
        r->cap = r->cap ? r->cap * 2 : 16;
        r->ids = v2_realloc(r->ids, r->cap * sizeof(uint64_t));
        r->objs = v2_realloc(r->objs, r->cap * sizeof(Obj *));
    }
    r->ids[r->n] = id;
    r->objs[r->n++] = o;
}

static V rd_value(Rd *r);

/* After a native call (16.8, DOCS 12.2): a list or dict it was given takes the values the run's
 * copy has after the call, its own items replaced as the run replaces them: over what a callback
 * left of the list (the run keeps a list or dict inside as itself only where C held a pointer to
 * its copy: that one comes as X_SAME). */
static void refill(Obj *mine, V fresh) {
    if (fresh.t == T_LIST) {
        List *a = (List *)mine, *b = (List *)fresh.o;
        for (size_t i = 0; i < b->len && i < a->len; i++) {
            V x = b->items[i];
            if (x.t == T_EMPTY) continue; /* C left it alone */
            v2_inc(x);
            v2_stored(mine, x.t);
            V old = a->items[i];
            a->items[i] = x;
            v2_rel(&old);
        }
    } else if (fresh.t == T_DICT) {
        Dict *a = (Dict *)mine, *b = (Dict *)fresh.o;
        for (size_t i = 0; i < b->used; i++) {
            DEnt *e = &b->e[i];
            if (!e->k) continue;
            v2_inc(e->v);
            e->k->h.rc++;
            v2_dict_set(a, e->k, e->v);
        }
    }
}

/* An error of the runtime's, with every field the run's has and what its place shows when it is
 * uncaught (2.4). */
static V rd_error(Rd *r) {
    Str *kind = get_str(&r->p), *msg = get_str(&r->p);
    V data = rd_value(r);
    Err *e = v2_error_new(kind, msg, data);
    e->cause = rd_value(r);
    e->hint = get_opt(&r->p);
    e->detail = get_opt(&r->p);
    ErrX *x = v2_arr(sizeof(ErrX));
    memset(x, 0, sizeof *x);
    x->lang = get_opt(&r->p);
    x->foreign_type = get_opt(&r->p);
    if (get_u8(&r->p)) {
        get_u32(&r->p);
        x->line = (int)get_u32(&r->p);
        x->col = (int)get_u32(&r->p);
        x->file = get_str(&r->p);
        x->text = get_str(&r->p);
        x->pad = (int)get_u32(&r->p);
    }
    x->nframes = -1;
    if (get_u8(&r->p)) {
        x->nframes = (int)get_u32(&r->p);
        x->frames = v2_arr((size_t)x->nframes * sizeof(Str *));
        for (int i = 0; i < x->nframes; i++) x->frames[i] = get_str(&r->p);
    }
    x->id = get_u64(&r->p);
    e->x = x;
    return v2_obj(T_ERROR, e);
}

static V rd_value(Rd *r) {
    switch (get_u8(&r->p)) {
    /* A native call's answer (`v2_foreign_call`): the list after it. */
    case X_WROTE: return rd_value(r);
    /* A list or dict the call was given, after it: C's values copied back into that one (12.2), or null. */
    case X_SAME: {
        uint64_t id = get_u64(&r->p);
        V fresh = rd_value(r);
        for (size_t i = 0; answering && i < answering->n; i++) {
            Obj *mine = answering->p[i];
            if ((uint64_t)(uintptr_t)mine != id) continue;
            refill(mine, fresh);
            v2_rel(&fresh);
            mine->rc++;
            return v2_obj(mine->kind, mine);
        }
        return fresh;
    }
    case X_NULL: return V2_NULLV;
    case X_KEPT: return (V){.t = T_EMPTY};
    case X_FALSE: return v2_bool(0);
    case X_TRUE: return v2_bool(1);
    case X_INT: return v2_int((int64_t)get_u64(&r->p));
    case X_FLOAT: return v2_float(v2_dbits(get_u64(&r->p)));
    case X_STR: return v2_str(get_str(&r->p));
    case X_BYTES: {
        size_t n = (size_t)get_u64(&r->p);
        Bytes *b = v2_bytes_new(r->p, n);
        r->p += n;
        return v2_obj(T_BYTES, b);
    }
    case X_LIST: {
        uint64_t id = get_u64(&r->p);
        size_t n = (size_t)get_u64(&r->p);
        List *l = v2_list_new(n);
        rd_open(r, id, &l->h);
        for (size_t i = 0; i < n; i++) v2_list_add(l, rd_value(r));
        r->n--;
        return v2_obj(T_LIST, l);
    }
    case X_DICT: {
        uint64_t id = get_u64(&r->p);
        size_t n = (size_t)get_u64(&r->p);
        Dict *d = v2_dict_new();
        rd_open(r, id, &d->h);
        for (size_t i = 0; i < n; i++) {
            Str *k = get_str(&r->p);
            v2_dict_put(d, k, rd_value(r));
        }
        r->n--;
        return v2_obj(T_DICT, d);
    }
    case X_REF: {
        uint64_t id = get_u64(&r->p);
        for (size_t i = r->n; i-- > 0;) {
            if (r->ids[i] != id) continue;
            v2_stored(r->objs[i], T_LIST); /* it will hold itself */
            r->objs[i]->rc++;
            return v2_obj(r->objs[i]->kind, r->objs[i]);
        }
        return V2_NULLV;
    }
    case X_ERROR: return rd_error(r);
    case X_FN: {
        /* One of this program's own functions, which the runtime holds while it sends it. */
        Func *f = (Func *)(uintptr_t)get_u64(&r->p);
        get_u8(&r->p);
        rd_skip(r);
        for (uint32_t n = get_u32(&r->p); n > 0; n--) {
            rd_skip(r);
            get_u8(&r->p);
        }
        if (get_u8(&r->p)) rd_skip(r);
        f->h.rc++;
        return v2_obj(T_FUNC, f);
    }
    case X_HOST: {
        Foreign *f = v2_obj_new(sizeof(Foreign), T_FOREIGN);
        f->id = get_u64(&r->p);
        int flags = get_u8(&r->p);
        f->func = (flags & HOST_FUNC) != 0;
        f->callable = (flags & HOST_CALLABLE) != 0;
        f->native = (flags & HOST_NATIVE) != 0;
        f->tag = get_str(&r->p);
        f->type = get_str(&r->p);
        f->plain = get_opt(&r->p);
        return v2_obj(T_FOREIGN, f);
    }
    }
    return V2_NULLV;
}

/* -- crossing ----------------------------------------------------------------------------------- */

/* What the program let go of: told to the runtime before the next call of it, never from inside
 * a free (the runtime may then let go of a V2 function in turn). */
static uint64_t *released;
static size_t nreleased, released_cap;

static void release_later(uint64_t id) {
    if (nreleased == released_cap) {
        released_cap = released_cap ? released_cap * 2 : 64;
        released = v2_realloc(released, released_cap * sizeof(uint64_t));
    }
    released[nreleased++] = id;
}

void v2_foreign_free(Foreign *f) {
    release_later(f->id);
    v2_decref_obj(&f->tag->h);
    v2_decref_obj(&f->type->h);
    if (f->plain) v2_decref_obj(&f->plain->h);
}

void v2_errx_free(ErrX *x) {
    Str *strs[] = {x->file, x->text, x->lang, x->foreign_type};
    for (int i = 0; i < 4; i++)
        if (strs[i]) v2_decref_obj(&strs[i]->h);
    for (int i = 0; i < x->nframes; i++) v2_decref_obj(&x->frames[i]->h);
    if (x->nframes > 0) v2_arr_free(x->frames, (size_t)x->nframes * sizeof(Str *));
    if (x->id) release_later(x->id);
    v2_arr_free(x, sizeof(ErrX));
}

/* Where the call of the runtime in progress is: a V2 function called back meanwhile is called
 * from there (5.7). And the scope of the block being reached, for 4.4's hint. */
static int cur_site = -1;
static Frame *cur_scope;

static V2At at_of(int site) {
    const Site *s = &v2_prog->sites[site];
    return (V2At){v2_file_ids[s->file], (uint32_t)s->line, (uint32_t)s->col};
}

/* Before a call of the runtime: what V2 printed goes out first, as a language's output comes
 * after it (9.9), and what the program let go of is let go there, in the order it was. */
static int cross(int site) {
    v2_out_flush_held();
    for (size_t i = 0; i < nreleased; i++) host->release(released[i]);
    nreleased = 0;
    int outer = cur_site;
    cur_site = site;
    return outer;
}

/* After it: its value into *out (NULL: dropped), or its error raised, or the program on its way
 * out with exit()'s code. */
static int crossed(int outer, int status, V2Buf buf, V *out) {
    cur_site = outer;
    Rd r = {buf.p, NULL, NULL, 0, 0};
    V v = rd_value(&r);
    free(buf.p);
    free(r.ids);
    free(r.objs);
    if (status == 2) v2_carried_exit((int)v.i);
    if (status == 1) {
        v2_set_error((Err *)v.o);
        return 1;
    }
    if (out) *out = v;
    else v2_rel(&v);
    return 0;
}

/* -- blocks (12.1) ------------------------------------------------------------------------------ */

int v2_block_begin(uint32_t file, uint32_t offset, int site, V *go) {
    V2Buf buf = {0};
    int outer = cross(site);
    return crossed(outer, host->block_begin(file, offset, &buf), buf, go);
}

int v2_block(uint32_t file, uint32_t offset, V *args, int n, int want, int site, Frame *env, V *out) {
    Buf b = {0};
    Objs open = {0};
    put_list(&b, NULL, (size_t)n);
    for (int i = 0; i < n; i++) put_value(&b, args[i], &open);
    free(open.p);
    V2Buf buf = {0};
    Frame *scope = cur_scope;
    cur_scope = env;
    int outer = cross(site);
    int status = host->block(file, offset, (const uint8_t *)b.p, b.len, want, &buf);
    cur_scope = scope;
    free(b.p);
    /* Let go of only now: the runtime read the handles among them by their ids. */
    for (int i = 0; i < n; i++) v2_rel(&args[i]);
    return crossed(outer, status, buf, out);
}

int v2_block_failed(uint32_t file, uint32_t offset, int site) {
    Buf b = {0};
    Objs open = {0};
    put_error(&b, v2_err, &open);
    free(open.p);
    V2Buf buf = {0};
    int outer = cross(site);
    int status = host->block_failed(file, offset, (const uint8_t *)b.p, b.len, &buf);
    free(b.p);
    crossed(outer, status, buf, NULL);
    return 1;
}

/* -- imports (13.4) ------------------------------------------------------------------------------ */

int v2_engine_import(uint32_t file, uint32_t lo, int site, int n, V *out) {
    V2Buf buf = {0};
    int outer = cross(site);
    V list;
    if (crossed(outer, host->import(file, lo, &buf), buf, &list)) return 1;
    List *l = (List *)list.o;
    for (int i = 0; i < n; i++) {
        out[i] = l->items[i];
        v2_inc(out[i]);
    }
    v2_rel(&list);
    return 0;
}

/* As the run's import declares a name: by name, in the scope's own frame, a constant. */
void v2_decl_named(Frame *f, Str *name, V *v) {
    V *s = v2_slot_named(f, name->p, name->len);
    if (s) v2_decl(s, v, 1);
    else v2_rel(v);
}

/* Each file's top-level frame, by its index, once its top level starts: kept for the run, as the
 * runtime's own run keeps them (13.6's `v2` routes read them). */
static Frame **tops;
void v2_carried_top(Frame *f) {
    if (!tops) tops = calloc((size_t)v2_prog->nfiles, sizeof(Frame *));
    int k = f->l->module;
    if (!tops || k < 0 || k >= v2_prog->nfiles) return;
    if (tops[k]) v2_decref_obj(&tops[k]->h);
    f->h.rc++;
    tops[k] = f;
}

/* -- what V2 does with a foreign value ---------------------------------------------------------- */

static uint64_t id_of(V v) { return ((Foreign *)v.o)->id; }

int v2_follow(V *o, Str *name, int site) {
    V2Buf buf = {0};
    int outer = cross(site);
    V v;
    if (crossed(outer, host->follow(id_of(*o), name->p, name->len, at_of(site), &buf), buf, &v)) return 1;
    v2_rel(o);
    *o = v;
    return 0;
}

/* A call of a compiled block's or an extern's function whose arguments need no bytes, most of them: -1 when it isn't
 * one, and nothing was called. C can change nothing in what it is given. */
static int plain_call(V f, const V *pos, int n, int site, V *out) {
    V2Plain args[8], got;
    if (n > 8) return -1;
    for (int i = 0; i < n; i++) {
        V v = pos[i];
        V2Plain *a = &args[i];
        switch (v.t) {
        case T_NULL: a->x = X_NULL; break;
        case T_BOOL: a->x = v.i ? X_TRUE : X_FALSE; break;
        case T_INT: a->x = X_INT, a->i = v.i; break;
        case T_FLOAT: a->x = X_FLOAT, a->f = v.f; break;
        case T_STR: a->x = X_STR, a->p = ((Str *)v.o)->p, a->n = ((Str *)v.o)->len; break;
        case T_FOREIGN: a->x = X_HOST, a->id = id_of(v); break;
        default: return -1;
        }
    }
    V2Buf buf = {0};
    int outer = cross(site);
    int status = host->plain(id_of(f), args, n, at_of(site), &got, &buf);
    if (status || got.x == X_WROTE) {
        if (status >= 0) return crossed(outer, status, buf, out);
        cur_site = outer;
        return -1;
    }
    cur_site = outer;
    if (out) *out = got.x == X_INT ? v2_int(got.i) : got.x == X_FLOAT ? v2_float(got.f) : got.x == X_NULL ? V2_NULLV : v2_bool(got.x == X_TRUE);
    return 0;
}

int v2_foreign_call(V f, Str *method, V *pos, int n, V *named, Str *const *names, int nn, int site, V *out) {
    if (!method && !nn && ((Foreign *)f.o)->func) {
        int failed = plain_call(f, pos, n, site, out);
        if (failed >= 0) {
            for (int i = 0; i < n; i++) v2_rel(&pos[i]);
            return failed;
        }
    }
    Buf b = {0};
    Objs open = {0};
    /* A function may be an extern's or a compiled block's: what it is given is kept for its
     * answer (X_SAME). */
    Objs sent = {0};
    if (!method && ((Foreign *)f.o)->func) recording = &sent;
    put_list(&b, NULL, 2);
    put_list(&b, NULL, (size_t)n);
    for (int i = 0; i < n; i++) put_value(&b, pos[i], &open);
    put_list(&b, NULL, (size_t)nn);
    for (int k = 0; k < nn; k++) {
        put_list(&b, NULL, 2);
        put_u8(&b, X_STR);
        put_str(&b, names[k]);
        put_value(&b, named[k], &open);
    }
    recording = NULL;
    free(open.p);
    V2Buf buf = {0};
    int outer = cross(site);
    int status = host->call(id_of(f), method ? method->p : NULL, method ? method->len : 0, (const uint8_t *)b.p, b.len, at_of(site), &buf);
    free(b.p);
    /* A native function's answer (an extern's or a compiled block's) is [its result or error,
     * each argument as the call left it, whether it raised]; reading it copied C's values back
     * into what was given (12.2, 16.8). */
    int native = status == 0 && buf.p && buf.n && buf.p[0] == X_WROTE;
    V got = V2_NULLV;
    Objs *outer_answer = answering;
    answering = &sent;
    int failed = crossed(outer, status, buf, native ? &got : out);
    answering = outer_answer;
    if (native && !failed) {
        List *l = (List *)got.o;
        if (l->items[2].t == T_BOOL && l->items[2].i) {
            v2_inc(l->items[0]);
            v2_set_error((Err *)l->items[0].o);
            failed = 1;
        } else if (out) {
            v2_put(out, l->items[0]);
            v2_inc(*out);
        }
        v2_rel(&got);
    }
    for (size_t i = 0; i < sent.n; i++) v2_decref_obj(sent.p[i]);
    free(sent.p);
    for (int i = 0; i < n; i++) v2_rel(&pos[i]);
    for (int k = 0; k < nn; k++) v2_rel(&named[k]);
    return failed;
}

/* has_lang(name) (7.3): the runtime's own builtin answers (23.6), as `call` with id 0 names it.
 * The argument is borrowed, as a builtin's are. */
int v2_carried_builtin(const char *name, V *a, int n, int site, V *out) {
    Buf b = {0};
    Objs open = {0};
    put_list(&b, NULL, 2);
    put_list(&b, NULL, (size_t)n);
    for (int i = 0; i < n; i++) put_value(&b, a[i], &open);
    put_list(&b, NULL, 0);
    free(open.p);
    V2Buf buf = {0};
    int outer = cross(site);
    int status = host->call(0, name, strlen(name), (const uint8_t *)b.p, b.len, at_of(site), &buf);
    free(b.p);
    return crossed(outer, status, buf, out);
}

int v2b_has_lang(V *a, int site, V *out) {
    return v2_carried_builtin("has_lang", a, 1, site, out);
}

/* h.name (attr 1), h[key] (0) or h[a:b] (2, key the list of both): key borrowed. */
static int get(V o, int attr, V key, int site, V *out) {
    Buf b = {0};
    Objs open = {0};
    put_value(&b, key, &open);
    free(open.p);
    V2Buf buf = {0};
    int outer = cross(site);
    int status = host->get(id_of(o), attr, (const uint8_t *)b.p, b.len, at_of(site), &buf);
    free(b.p);
    return crossed(outer, status, buf, out);
}

static int set(V o, int attr, V key, V v, int site) {
    Buf b = {0};
    Objs open = {0};
    put_list(&b, NULL, 2);
    put_value(&b, key, &open);
    put_value(&b, v, &open);
    free(open.p);
    V2Buf buf = {0};
    int outer = cross(site);
    int status = host->set(id_of(o), attr, (const uint8_t *)b.p, b.len, at_of(site), &buf);
    free(b.p);
    return crossed(outer, status, buf, NULL);
}

int v2_foreign_member(V o, Str *name, int site, V *out) { return get(o, 1, v2_obj(T_STR, name), site, out); }
int v2_foreign_set_member(V o, Str *name, V v, int site) { return set(o, 1, v2_obj(T_STR, name), v, site); }
int v2_foreign_index(V o, V k, int site, V *out) { return get(o, 0, k, site, out); }
int v2_foreign_slice(V o, V ends, int site, V *out) { return get(o, 2, ends, site, out); }
int v2_foreign_set_index(V o, V k, V v, int site) { return set(o, 0, k, v, site); }

int v2_foreign_len(V v, int site, V *out) {
    V2Buf buf = {0};
    int outer = cross(site);
    return crossed(outer, host->len(id_of(v), at_of(site), &buf), buf, out);
}

int v2_foreign_str(Buf *b, V v, int site) {
    V2Buf buf = {0};
    V s;
    int outer = cross(site);
    if (crossed(outer, host->str(id_of(v), at_of(site), &buf), buf, &s)) return 1;
    if (s.t == T_STR) v2_buf_add(b, ((Str *)s.o)->p, ((Str *)s.o)->len);
    v2_rel(&s);
    return 0;
}

int v2_foreign_to_data(V v, int site, V *out) {
    V2Buf buf = {0};
    int outer = cross(site);
    return crossed(outer, host->to_data(id_of(v), at_of(site), &buf), buf, out);
}

int v2_foreign_eq(V a, V b) { return host->eq(id_of(a), id_of(b)); }
int v2_errx_eq(const ErrX *a, const ErrX *b) { return a->id == b->id || host->eq(a->id, b->id); }

/* `for … in h` (11.4). Until the first item is asked for, x is the handle; then x is
 * [iterator, the items in hand, h]. it->a: -1 before that, then the items given so far * 4, +1
 * for a mapping (whose items are [key, value]), +2 once the iterator is done; it->step: the
 * loop's site; it->i, it->n: the next of the items in hand and how many they are. */
void v2_foreign_iter(Iter *it, int site) {
    it->kind = V2_IT_FOREIGN;
    it->i = it->n = 0;
    it->a = -1;
    it->step = site;
}

int v2_foreign_next(V *x, Iter *it, int two, V *a, V *b) {
    int site = (int)it->step;
    if (it->a < 0) {
        V2Buf buf = {0};
        V r;
        int outer = cross(site);
        if (crossed(outer, host->iter(id_of(*x), two, at_of(site), &buf), buf, &r)) return -1;
        List *got = (List *)r.o, *state = v2_list_new(3);
        v2_inc(got->items[0]);
        v2_list_push(state, got->items[0]);
        v2_list_push(state, v2_obj(T_LIST, v2_list_new(0)));
        v2_list_push(state, *x);
        it->a = got->items[1].i ? 1 : 0;
        v2_rel(&r);
        *x = v2_obj(T_LIST, state);
    }
    List *state = (List *)x->o;
    for (;;) {
        List *items = (List *)state->items[1].o;
        if (it->i < it->n) {
            V item = items->items[it->i];
            items->items[it->i++] = V2_NULLV;
            int64_t index = it->a >> 2;
            it->a += 4;
            if (!(it->a & 1)) {
                if (two) *a = v2_int(index);
                *b = item;
                return 1;
            }
            if (item.t != T_LIST || ((List *)item.o)->len != 2) {
                v2_rel(&item);
                v2_fail("ProtocolError", "language '%s' sent a mapping item that is not a pair", ((Foreign *)state->items[2].o)->tag->p);
                v2_raise(site);
                return -1;
            }
            List *pair = (List *)item.o;
            V k = pair->items[0], v = pair->items[1];
            v2_inc(k);
            if (two) {
                v2_inc(v);
                *a = k;
                *b = v;
            } else {
                *b = k;
            }
            v2_rel(&item);
            return 1;
        }
        if (it->a & 2) return 0;
        V2Buf buf = {0};
        V r;
        int outer = cross(site);
        if (crossed(outer, host->next(id_of(state->items[0]), at_of(site), &buf), buf, &r)) return -1;
        List *got = (List *)r.o;
        V old = state->items[1];
        state->items[1] = got->items[0];
        got->items[0] = V2_NULLV;
        if (got->items[1].i) it->a |= 2;
        v2_rel(&old);
        v2_rel(&r);
        it->i = 0;
        it->n = ((List *)state->items[1].o)->len;
    }
}

/* -- TypeErrors about handles (11.7; ops.rs handle_hint and operand_hint, builtins.rs
 *    number_error and str_arg) ------------------------------------------------------------------ */

/* handles.rs native_ops */
const char *v2_native_ops(V v) {
    return strcmp(((Foreign *)v.o)->type->p, "char*") ? "native pointers support no operations — pass them to extern functions"
                                                      : "a char* is a pointer, not text — declare the function const char* to get a str";
}

static void handle_hint(Buf *b, V v, const char *py, const char *js, const char *lua) {
    if (!V2_HANDLE(v)) return;
    if (V2_NATIVE_PTR(v)) {
        const char *ops = v2_native_ops(v), *dash = strstr(ops, " — ");
        v2_buf_fmt(b, " — %.*s: %s", (int)(dash - ops), ops, dash + strlen(" — "));
        return;
    }
    const char *tag = ((Foreign *)v.o)->tag->p, *example = py;
    if (!strcmp(tag, "js")) example = js;
    else if (!strcmp(tag, "lua")) example = lua;
    v2_buf_fmt(b, " — do it inside a block of its language, as in @%s(h) { %s }, or call a method on it; to_data(h) converts one that holds plain data (lists, dicts, numbers, text)", tag, example);
}

/* An integer too big for V2's int: a Python int or a JavaScript bigint comes as a handle only then (9.1). */
static int big(V v) {
    if (!V2_HANDLE(v)) return 0;
    const char *type = ((Foreign *)v.o)->type->p;
    return !strcmp(type, "int") || !strcmp(type, "bigint");
}

static void message(Buf *b, const char *fmt, va_list ap) {
    char text[512];
    vsnprintf(text, sizeof text, fmt, ap);
    v2_buf_str(b, text);
}

int v2_handle_fail(V h, const char *py, const char *js, const char *lua, const char *fmt, ...) {
    Buf b = {0};
    va_list ap;
    va_start(ap, fmt);
    message(&b, fmt, ap);
    va_end(ap);
    handle_hint(&b, h, py, js, lua);
    return v2_fail_str("TypeError", v2_buf_take(&b));
}

int v2_operand_fail(V a, V b2, const char *example, const char *fmt, ...) {
    Buf b = {0};
    va_list ap;
    va_start(ap, fmt);
    message(&b, fmt, ap);
    va_end(ap);
    if (big(a) || big(b2)) v2_buf_str(&b, " — this integer needs more than 64 bits, which V2's int doesn't have: keep the arithmetic in the block");
    else handle_hint(&b, V2_HANDLE(a) ? a : b2, example, example, example);
    return v2_fail_str("TypeError", v2_buf_take(&b));
}

int v2_number_fail(V h, int is_int, const char *fmt, ...) {
    Buf b = {0}, hint = {0};
    va_list ap;
    va_start(ap, fmt);
    message(&b, fmt, ap);
    va_end(ap);
    const char *tag = ((Foreign *)h.o)->tag->p;
    int js = !strcmp(tag, "js") || !strcmp(tag, "ts");
    if (V2_NATIVE_PTR(h))
        v2_buf_str(&hint, v2_native_ops(h));
    else if (is_int && big(h))
        v2_buf_fmt(&hint, "this integer needs more than 64 bits, which V2's int doesn't have: keep the math in the block, or use @%s(h) { %s } for its digits or @%s(h) { %s }", tag,
                   js ? "h.toString()" : "str(h)", tag, js ? "Number(h)" : "float(h)");
    else
        v2_buf_fmt(&hint, "convert it in its language, as in @%s(h) { %s }", tag, js ? (is_int ? "Math.trunc(Number(h))" : "Number(h)") : (is_int ? "int(h)" : "float(h)"));
    int r = v2_fail_hint("TypeError", hint.p, "%s", b.p);
    free(b.p);
    free(hint.p);
    return r;
}

int v2_str_handle_fail(V h, const char *f, const char *param) {
    Buf hint = {0};
    if (V2_NATIVE_PTR(h)) v2_buf_str(&hint, v2_native_ops(h));
    else v2_buf_fmt(&hint, "pass its text, as in %s(str(h))", f);
    int r = v2_fail_hint("TypeError", hint.p, "%s() argument '%s' must be a str, got handle", f, param);
    free(hint.p);
    return r;
}

/* -- what the runtime calls --------------------------------------------------------------------- */

/* exit() (5.10) ends the run from wherever it is called: back to the innermost entry from the
 * runtime, which goes on to the next one out (a V2 function called from a block returns 2, the
 * runtime unwinds, and its caller here exits again), until v2_carried returns the code. */
typedef struct Entry {
    jmp_buf buf;
    struct Entry *outer;
} Entry;
static Entry *entry;
static int exit_code, ended_early = 1;

_Noreturn void v2_carried_exit(int code) {
    exit_code = code;
    longjmp(entry->buf, 1);
}

_Noreturn void v2_carried_stop(int code) {
    host->stop(code);
    _exit(code);
}

/* For the runtime's interrupt path (6.5), from its own thread: what the program holds for
 * stdout. */
__attribute__((visibility("default"))) void v2_carried_held(void) {
    v2_out_held();
}

static const unsigned char not_yet;
const volatile unsigned char *v2_interrupted = &not_yet;

void v2_carried_stopped(void) {
    host->stopped();
}

/* parallel's copies, made by the runtime (5.15): 1 before them (the output lock held, so the
 * flusher thread doesn't hold it in a copy), 0 after them, 2 in a copy (let go of; what is held
 * for stdout dropped, and what input() read ahead, which isn't the copy's). */
size_t v2_stdin_take(size_t most, const uint8_t **p);
void v2_stdin_give(const uint8_t *p, size_t n);
int v2_stdin_settle(void);
void v2_stdin_forget(void);

__attribute__((visibility("default"))) void v2_carried_fork(int how) {
    if (how != 2) {
        v2_out_fork_lock(how);
        return;
    }
    v2_look_later();
    v2_out_in_copy();
    v2_stdin_forget();
}

int v2_carried_echo(int off) {
    return host->echo(off);
}

int v2_carried_flush_native(void) {
    return host->flush_native();
}

static void give(V2Buf *out, V v) {
    Buf b = {0};
    Objs open = {0};
    put_value(&b, v, &open);
    free(open.p);
    out->p = (uint8_t *)b.p;
    out->n = b.len;
}

/* The site the runtime's call of a V2 function is made from, as the record of the call keeps
 * it: where the runtime says (a request of a line's place, 12.7, isn't the program's call in
 * progress), found in the program's sites by place, else by line; else the call in progress. */
static int site_at(V2At at) {
    if (cur_site >= 0) {
        V2At here = at_of(cur_site);
        if (here.file == at.file && here.line == at.line) return cur_site;
    }
    int line = -1;
    for (int i = 0; i < v2_nsites; i++) {
        V2At s = at_of(i);
        if (s.file != at.file || s.line != at.line) continue;
        if (s.col == at.col) return i;
        if (line < 0) line = i;
    }
    return line >= 0 ? line : cur_site;
}

static int prog_call(uint64_t id, const uint8_t *args, size_t n, V2At at, V2Buf *out) {
    (void)n;
    Rd r = {args, NULL, NULL, 0, 0};
    V both = rd_value(&r);
    free(r.ids);
    free(r.objs);
    /* [positional, [[name, value], …]] as v2_call_lists takes them: two lists and the names */
    List *named = (List *)((List *)both.o)->items[1].o;
    Str **names = v2_alloc((named->len + 1) * sizeof(Str *));
    V call[3];
    call[0] = v2_obj(T_FUNC, (void *)(uintptr_t)id);
    v2_inc(call[0]);
    call[1] = ((List *)both.o)->items[0];
    v2_inc(call[1]);
    call[2] = v2_obj(T_LIST, v2_list_new(named->len));
    for (size_t k = 0; k < named->len; k++) {
        List *pair = (List *)named->items[k].o;
        names[k] = (Str *)pair->items[0].o;
        v2_inc(pair->items[1]);
        v2_list_push((List *)call[2].o, pair->items[1]);
    }
    Entry here;
    here.outer = entry;
    entry = &here;
    int status, calls = v2_ncalls;
    V res = V2_NULLV;
    if (setjmp(here.buf)) {
        entry = here.outer;
        v2_ncalls = calls;
        give(out, v2_int(exit_code));
        return 2;
    }
    status = v2_call_lists(&call[0], &call[1], &call[2], names, site_at(at), &res);
    entry = here.outer;
    free(names);
    v2_rel(&both);
    /* What it printed goes out before the language that called it prints more (9.9). */
    v2_out_flush();
    if (status) {
        v2_err->h.rc++;
        res = v2_obj(T_ERROR, v2_err);
    }
    give(out, res);
    v2_rel(&res);
    return status;
}

static void prog_release(uint64_t id) { v2_decref_obj((Obj *)(uintptr_t)id); }

static int prog_depth(void) { return v2_ncalls; }

static void prog_frame(int i, const char **name, size_t *name_len, const char **file, size_t *file_len, int *line) {
    const CallRec *c = &v2_calls[v2_ncalls - 1 - i];
    const Site *s = &v2_prog->sites[c->site];
    Str *display = v2_prog->files[s->file].display;
    *name = c->name ? c->name->p : NULL;
    *name_len = c->name ? c->name->len : 0;
    *file = display->p;
    *file_len = display->len;
    *line = s->line;
}

static int prog_top(uint32_t file, const char *name, size_t n, V2Buf *out) {
    for (int k = 0; k < v2_prog->nfiles; k++) {
        if (v2_file_ids[k] != file || !tops || !tops[k]) continue;
        V *s = v2_slot_named(tops[k], name, n);
        if (!s || s->t == T_EMPTY) continue;
        give(out, *s);
        return s->konst ? 2 : 1;
    }
    return 0;
}

static int prog_name(const char *name, size_t n) {
    Frame *f = cur_scope;
    V *s = v2_find(&f, name, n);
    if (!s) return 0;
    if (s->t != T_FUNC) return V2_NATIVE_PTR(*s) ? 5 : s->t == T_FOREIGN ? 3 : 4;
    const Builtin *b = ((Func *)s->o)->bi;
    return !b ? 2 : b->name->len == n && !memcmp(b->name->p, name, n) ? 1 : 3;
}

__attribute__((visibility("default"))) int v2_carried(const V2Host *h, V2Prog *prog, int argc, char **argv, size_t stack, int *early) {
    host = h;
    v2_interrupted = h->interrupted;
    *prog = (V2Prog){prog_call, prog_release, prog_depth, prog_frame, prog_name, prog_top, v2_stdin_take, v2_stdin_give, v2_stdin_settle};
    v2_share_last_bytes(h->last_byte, h->last_err_byte, h->wrote_at);
    v2_program_dir = h->dir;
    /* The runtime's thread, signals and streams are as a run's: only the program's own state. */
    v2_setup(argc, argv, v2_program);
    v2_stack_size = stack;
    v2_stack_low = (uintptr_t)__builtin_frame_address(0) - stack / 8 * 7;
    Entry top;
    top.outer = NULL;
    entry = &top;
    if (setjmp(top.buf)) {
        /* bit 0: exit() or an uncaught error ended it; bits 1 and 2: its end of output lost what
         * it reported, or found stdout's reader gone (6.5) */
        *early = ended_early | v2_out_ended() << 1;
        return exit_code;
    }
    int code = v2_run_entry();
    ended_early = code != 0;
    v2_exit(code);
}
