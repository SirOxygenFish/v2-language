/* from_json and to_json (DOCS 5.10, INTERNALS 10.1, 10.2): what `v2 app.v2` does with
 * serde_json, written again so built programs give the same values and the same errors. The
 * parser follows serde_json's own steps (de.rs, read.rs), since its error messages and positions
 * are part of what a program sees; the writer follows its compact form, and the pretty form of
 * src/codec/json.rs. */
#include "v2rt.h"

#include <errno.h>
#include <math.h>
#include <stdio.h>

#define MAX_JSON_DEPTH 1000

typedef struct JP {
    const unsigned char *s;
    size_t n, i;
} JP;

/* -- positions ------------------------------------------------------------------------------- */

/* serde_json's position of byte index `at` (its line, and the column V2 reports: characters,
 * not bytes, from the line's start up to `at`, a character cut at `at` counted whole). */
static void position(const unsigned char *s, size_t at, size_t *line, size_t *col) {
    size_t sol = 0, l = 1;
    for (size_t k = 0; k < at; k++)
        if (s[k] == '\n') {
            sol = k + 1;
            l++;
        }
    size_t c = 0;
    for (size_t k = sol; k < at; k++)
        if ((s[k] & 0xC0) != 0x80) c++;
    *line = l;
    *col = c;
}

static int invalid(size_t line, size_t col, const char *what) {
    return v2_fail("ValueError", "invalid JSON at line %zu column %zu: %s", line, col, what);
}

/* An error at serde_json's index `at`. */
static int fail_at(JP *p, size_t at, const char *what) {
    size_t line, col;
    position(p->s, at, &line, &col);
    return invalid(line, col, what);
}

/* serde_json's `error` (caused by a byte already read) and `peek_error` (by the next one). */
static int err(JP *p, const char *what) { return fail_at(p, p->i, what); }
static int peek_err(JP *p, const char *what) { return fail_at(p, p->i + 1 < p->n ? p->i + 1 : p->n, what); }

#define SURROGATE "a \\u escape of half a surrogate pair (\\ud800 to \\udfff) without its other half, which isn't text"

/* -- the byte scan (src/codec/json.rs `scan`) --------------------------------------------------- */

/* Outside strings: nesting past 1,000 levels, and integer tokens outside i64, which V2 refuses
 * before parsing (10.2). Columns count characters. */
static int scan(const unsigned char *b, size_t n) {
    size_t line = 1, col = 0, depth = 0, i = 0;
    while (i < n) {
        unsigned char c = b[i];
        if ((c & 0xC0) != 0x80) col++;
        if (c == '\n') {
            line++;
            col = 0;
        } else if (c == '"') {
            i++;
            while (i < n && b[i] != '"') {
                size_t step = b[i] == '\\' ? 2 : 1;
                size_t end = i + step < n ? i + step : n;
                for (size_t k = i; k < end; k++) {
                    if (b[k] == '\n') {
                        line++;
                        col = 0;
                    } else if ((b[k] & 0xC0) != 0x80)
                        col++;
                }
                i += step;
            }
            col++;
        } else if (c == '[' || c == '{') {
            depth++;
            if (depth > MAX_JSON_DEPTH) {
                char what[64];
                snprintf(what, sizeof what, "nested deeper than %d levels", MAX_JSON_DEPTH);
                return invalid(line, col, what);
            }
        } else if (c == ']' || c == '}') {
            if (depth) depth--;
        } else if (c == '-' || (c >= '0' && c <= '9')) {
            size_t start = i, start_col = col;
            while (i + 1 < n) {
                unsigned char d = b[i + 1];
                if (!((d >= '0' && d <= '9') || d == '.' || d == 'e' || d == 'E' || d == '+' || d == '-')) break;
                i++;
                col++;
            }
            size_t ds = start + (b[start] == '-');
            int integral = ds <= i;
            for (size_t k = ds; k <= i && integral; k++) integral = b[k] >= '0' && b[k] <= '9';
            if (integral) {
                /* Does the token fit an i64? */
                uint64_t lim = b[start] == '-' ? (uint64_t)INT64_MAX + 1 : (uint64_t)INT64_MAX, v = 0;
                int fits = 1;
                for (size_t k = ds; k <= i && fits; k++) {
                    unsigned d = b[k] - '0';
                    if (v > (lim - d) / 10) fits = 0;
                    else v = v * 10 + d;
                }
                if (!fits)
                    return v2_fail("ValueError",
                                   "JSON at line %zu column %zu holds an integer beyond V2's 64-bit range (the JSON itself is "
                                   "fine): parse it in a @py block, as in @py(text) { import json; json.loads(text) }, or "
                                   "have the number written as a string",
                                   line, start_col);
            }
        }
        i++;
    }
    return 0;
}

/* -- the parser (serde_json's Deserializer over a &str) ------------------------------------------ */

static int ws(JP *p) {
    while (p->i < p->n) {
        unsigned char c = p->s[p->i];
        if (c != ' ' && c != '\n' && c != '\t' && c != '\r') return c;
        p->i++;
    }
    return -1;
}

static int value(JP *p, V *out);

static int ident(JP *p, const char *rest) {
    for (; *rest; rest++) {
        if (p->i >= p->n) return err(p, "EOF while parsing a value");
        if (p->s[p->i++] != (unsigned char)*rest) return err(p, "expected ident");
    }
    return 0;
}

static int digit_at(JP *p) { return p->i < p->n && p->s[p->i] >= '0' && p->s[p->i] <= '9'; }

/* A number after its sign (`start` is where the token began, its `-` included). */
static int number(JP *p, size_t start, int positive, V *out) {
    if (p->i >= p->n) return err(p, "EOF while parsing a value");
    unsigned char c = p->s[p->i++];
    int nonzero = 0, is_float = 0;
    if (c == '0') {
        if (digit_at(p)) return peek_err(p, "invalid number");
    } else if (c >= '1' && c <= '9') {
        nonzero = 1;
        while (digit_at(p)) p->i++;
    } else
        return err(p, "invalid number");
    if (p->i < p->n && p->s[p->i] == '.') {
        is_float = 1;
        p->i++;
        size_t first = p->i;
        while (digit_at(p)) nonzero |= p->s[p->i++] != '0';
        if (p->i == first) return peek_err(p, p->i < p->n ? "invalid number" : "EOF while parsing a value");
    }
    if (p->i < p->n && (p->s[p->i] == 'e' || p->s[p->i] == 'E')) {
        is_float = 1;
        p->i++;
        int positive_exp = 1;
        if (p->i < p->n && (p->s[p->i] == '+' || p->s[p->i] == '-')) positive_exp = p->s[p->i++] == '+';
        if (p->i >= p->n) return err(p, "EOF while parsing a value");
        unsigned char d = p->s[p->i++];
        if (d < '0' || d > '9') return err(p, "invalid number");
        int32_t exp = d - '0';
        while (digit_at(p)) {
            int dg = p->s[p->i++] - '0';
            if (exp > (INT32_MAX - dg) / 10) {
                /* Past i32: an error instead of infinity, or zero. */
                if (nonzero && positive_exp) return err(p, "number out of range");
                while (digit_at(p)) p->i++;
                v2_put(out, v2_float(positive ? 0.0 : -0.0));
                return 0;
            }
            exp = exp * 10 + dg;
        }
    }
    size_t len = p->i - start;
    if (!is_float) {
        /* An integer: one that fits i64 (the scan made sure of it when it matters), or -0. */
        uint64_t v = 0;
        int over = 0;
        for (size_t k = start + !positive; k < p->i; k++) {
            unsigned dg = p->s[k] - '0';
            if (v > (UINT64_MAX - dg) / 10) over = 1;
            else v = v * 10 + dg;
        }
        if (positive && !over && v <= (uint64_t)INT64_MAX) {
            v2_put(out, v2_int((int64_t)v));
            return 0;
        }
        if (!positive && !over && v != 0 && v <= (uint64_t)INT64_MAX + 1) {
            v2_put(out, v2_int(v == (uint64_t)INT64_MAX + 1 ? INT64_MIN : -(int64_t)v));
            return 0;
        }
    }
    char small[64];
    char *t = len < sizeof small ? small : v2_alloc(len + 1);
    memcpy(t, p->s + start, len);
    t[len] = 0;
    double f = strtod(t, NULL);
    if (t != small) free(t);
    if (isinf(f)) return err(p, "number out of range");
    v2_put(out, v2_float(f));
    return 0;
}

static int hex4(JP *p, unsigned *out) {
    if (p->n - p->i < 4) {
        p->i = p->n;
        return err(p, "EOF while parsing a string");
    }
    unsigned v = 0;
    int ok = 1;
    for (int k = 0; k < 4; k++) {
        unsigned char c = p->s[p->i + k];
        unsigned d;
        if (c >= '0' && c <= '9') d = c - '0';
        else if (c >= 'a' && c <= 'f') d = c - 'a' + 10;
        else if (c >= 'A' && c <= 'F') d = c - 'A' + 10;
        else {
            ok = 0;
            d = 0;
        }
        v = v * 16 + d;
    }
    p->i += 4;
    if (!ok) return err(p, "invalid escape");
    *out = v;
    return 0;
}

static void put_cp(Buf *b, uint32_t c) {
    char u[4];
    size_t n;
    if (c < 0x80) {
        u[0] = (char)c;
        n = 1;
    } else if (c < 0x800) {
        u[0] = (char)(0xC0 | (c >> 6));
        u[1] = (char)(0x80 | (c & 0x3F));
        n = 2;
    } else if (c < 0x10000) {
        u[0] = (char)(0xE0 | (c >> 12));
        u[1] = (char)(0x80 | ((c >> 6) & 0x3F));
        u[2] = (char)(0x80 | (c & 0x3F));
        n = 3;
    } else {
        u[0] = (char)(0xF0 | (c >> 18));
        u[1] = (char)(0x80 | ((c >> 12) & 0x3F));
        u[2] = (char)(0x80 | ((c >> 6) & 0x3F));
        u[3] = (char)(0x80 | (c & 0x3F));
        n = 4;
    }
    v2_buf_add(b, u, n);
}

static int escape(JP *p, Buf *b) {
    if (p->i >= p->n) return err(p, "EOF while parsing a string");
    unsigned char c = p->s[p->i++];
    switch (c) {
    case '"': v2_buf_add(b, "\"", 1); return 0;
    case '\\': v2_buf_add(b, "\\", 1); return 0;
    case '/': v2_buf_add(b, "/", 1); return 0;
    case 'b': v2_buf_add(b, "\b", 1); return 0;
    case 'f': v2_buf_add(b, "\f", 1); return 0;
    case 'n': v2_buf_add(b, "\n", 1); return 0;
    case 'r': v2_buf_add(b, "\r", 1); return 0;
    case 't': v2_buf_add(b, "\t", 1); return 0;
    case 'u': break;
    default: return err(p, "invalid escape");
    }
    unsigned n;
    if (hex4(p, &n)) return 1;
    if (n >= 0xDC00 && n <= 0xDFFF) return err(p, SURROGATE);
    if (n < 0xD800 || n > 0xDBFF) {
        put_cp(b, n);
        return 0;
    }
    /* A leading surrogate: `\u` and a trailing one must follow. */
    if (p->i >= p->n) return err(p, "EOF while parsing a string");
    if (p->s[p->i++] != '\\') return err(p, SURROGATE);
    if (p->i >= p->n) return err(p, "EOF while parsing a string");
    if (p->s[p->i++] != 'u') return err(p, SURROGATE);
    unsigned n2;
    if (hex4(p, &n2)) return 1;
    if (n2 < 0xDC00 || n2 > 0xDFFF) return err(p, SURROGATE);
    put_cp(b, (((n - 0xD800) << 10) | (n2 - 0xDC00)) + 0x10000);
    return 0;
}

/* A string's text, its opening quote already read. */
static int string(JP *p, Str **out) {
    Buf b = {0};
    size_t start = p->i;
    for (;;) {
        while (p->i < p->n) {
            unsigned char c = p->s[p->i];
            if (c == '"' || c == '\\' || c < 0x20) break;
            p->i++;
        }
        if (p->i == p->n) {
            free(b.p);
            return err(p, "EOF while parsing a string");
        }
        unsigned char c = p->s[p->i];
        if (c == '"') {
            Str *s;
            if (!b.p) s = v2_str_new((const char *)p->s + start, p->i - start);
            else {
                v2_buf_add(&b, (const char *)p->s + start, p->i - start);
                s = v2_buf_take(&b);
            }
            p->i++;
            *out = s;
            return 0;
        }
        if (c == '\\') {
            v2_buf_add(&b, (const char *)p->s + start, p->i - start);
            p->i++;
            if (escape(p, &b)) {
                free(b.p);
                return 1;
            }
            start = p->i;
            continue;
        }
        p->i++;
        free(b.p);
        return err(p, "control character (\\u0000-\\u001F) found while parsing a string");
    }
}

static int list(JP *p, V *out) {
    List *l = v2_list_new(0);
    V lv = v2_obj(T_LIST, l);
    int first = 1;
    for (;;) {
        int c = ws(p);
        if (c < 0) {
            v2_rel(&lv);
            return peek_err(p, "EOF while parsing a list");
        }
        if (c == ']') break;
        if (first) first = 0;
        else if (c == ',') {
            p->i++;
            c = ws(p);
            if (c == ']' || c < 0) {
                v2_rel(&lv);
                return peek_err(p, c < 0 ? "EOF while parsing a value" : "trailing comma");
            }
        } else {
            v2_rel(&lv);
            return peek_err(p, "expected `,` or `]`");
        }
        V item;
        if (value(p, &item)) {
            v2_rel(&lv);
            return 1;
        }
        v2_list_add(l, item);
    }
    p->i++;
    v2_put(out, lv);
    return 0;
}

static int dict(JP *p, V *out) {
    Dict *d = v2_dict_new();
    V dv = v2_obj(T_DICT, d);
    int first = 1;
    for (;;) {
        int c = ws(p);
        const char *bad = NULL;
        if (c < 0) bad = "EOF while parsing an object";
        else if (c == '}') break;
        else if (first) {
            first = 0;
            if (c != '"') bad = "key must be a string";
        } else if (c == ',') {
            p->i++;
            c = ws(p);
            if (c < 0) bad = "EOF while parsing a value";
            else if (c == '}') bad = "trailing comma";
            else if (c != '"') bad = "key must be a string";
        } else
            bad = "expected `,` or `}`";
        if (bad) {
            v2_rel(&dv);
            return peek_err(p, bad);
        }
        p->i++;
        Str *k;
        if (string(p, &k)) {
            v2_rel(&dv);
            return 1;
        }
        c = ws(p);
        if (c != ':') {
            V kv = v2_obj(T_STR, k);
            v2_rel(&kv);
            v2_rel(&dv);
            return peek_err(p, c < 0 ? "EOF while parsing an object" : "expected `:`");
        }
        p->i++;
        V x;
        if (value(p, &x)) {
            V kv = v2_obj(T_STR, k);
            v2_rel(&kv);
            v2_rel(&dv);
            return 1;
        }
        /* A key twice: the last value, at the first key's place. */
        v2_dict_put(d, k, x);
    }
    p->i++;
    v2_put(out, dv);
    return 0;
}

static int value(JP *p, V *out) {
    int c = ws(p);
    if (c < 0) return peek_err(p, "EOF while parsing a value");
    switch (c) {
    case 'n':
        p->i++;
        if (ident(p, "ull")) return 1;
        v2_put(out, V2_NULLV);
        return 0;
    case 't':
        p->i++;
        if (ident(p, "rue")) return 1;
        v2_put(out, v2_bool(1));
        return 0;
    case 'f':
        p->i++;
        if (ident(p, "alse")) return 1;
        v2_put(out, v2_bool(0));
        return 0;
    case '-': {
        size_t start = p->i++;
        return number(p, start, 0, out);
    }
    case '"': {
        p->i++;
        Str *s;
        if (string(p, &s)) return 1;
        v2_put(out, v2_obj(T_STR, s));
        return 0;
    }
    case '[': p->i++; return list(p, out);
    case '{': p->i++; return dict(p, out);
    default:
        if (c >= '0' && c <= '9') return number(p, p->i, 1, out);
        return peek_err(p, "expected value");
    }
}

/* from_json(text) (5.10). */
int v2b_from_json(V *a, int site, V *out) {
    (void)site;
    if (V2_HANDLE(a[0])) return v2_str_handle_fail("from_json", "text");
    if (a[0].t != T_STR) return v2_fail("TypeError", "from_json() argument 'text' must be a str, got %s", v2_type_name(a[0]));
    Str *t = (Str *)a[0].o;
    JP p = {(const unsigned char *)t->p, t->len, 0};
    /* One leading byte-order mark, as RFC 8259 allows. */
    if (p.n >= 3 && memcmp(p.s, "\xEF\xBB\xBF", 3) == 0) {
        p.s += 3;
        p.n -= 3;
    }
    if (scan(p.s, p.n)) return 1;
    int c = ws(&p);
    if (c < 0) return v2_fail("ValueError", "invalid JSON: the text is empty");
    V v;
    if (value(&p, &v)) return 1;
    /* Exactly one value: anything but JSON whitespace after it is an error (serde_json's
     * StreamDeserializer, and V2's check after it, both place it at that character). */
    if (ws(&p) >= 0) {
        v2_rel(&v);
        return peek_err(&p, "trailing characters");
    }
    v2_put(out, v);
    return 0;
}

/* -- the writer ----------------------------------------------------------------------------- */

typedef struct JW {
    Buf b;
    size_t indent; /* SIZE_MAX: compact */
    int big;       /* a padding didn't fit: "result too large", unless another error comes */
    struct {
        Obj *o;
        Str *key; /* in a dict: the key at hand; in a list the item's index is */
        size_t i;
    } open[MAX_JSON_DEPTH];
    int depth;
} JW;

/* A newline and indent * level spaces, the size checked first (5.3). */
static void pad(JW *w, size_t level) {
    if (w->big) return;
    size_t n;
    if (__builtin_mul_overflow(w->indent, level, &n) || n >= (size_t)PTRDIFF_MAX - w->b.len - 2) {
        w->big = 1;
        return;
    }
    size_t need = w->b.len + n + 2;
    if (need > w->b.cap) {
        size_t cap = w->b.cap * 2 > need ? w->b.cap * 2 : need;
        char *q = realloc(w->b.p, cap);
        if (!q) q = realloc(w->b.p, cap = need);
        if (!q) {
            w->big = 1;
            return;
        }
        w->b.p = q;
        w->b.cap = cap;
    }
    w->b.p[w->b.len++] = '\n';
    memset(w->b.p + w->b.len, ' ', n);
    w->b.len += n;
    w->b.p[w->b.len] = 0;
}

/* Where the text goes on, with room for n bytes and a NUL. */
static inline char *room(JW *w, size_t n) {
    if (w->b.len + n + 1 > w->b.cap) v2_buf_room(&w->b, n);
    return w->b.p + w->b.len;
}

static inline void add(JW *w, const char *s, size_t n) {
    if (w->big) return;
    memcpy(room(w, n), s, n);
    w->b.len += n;
}

/* How many bytes at s, up to n, stand in a JSON string as they are. */
static size_t plain_bytes(const char *s, size_t n) {
    const uint64_t ones = 0x0101010101010101, high = ones << 7;
    size_t k = 0;
    for (; k + 8 <= n; k += 8) {
        uint64_t x;
        memcpy(&x, s + k, 8);
        uint64_t quote = x ^ ones * '"', slash = x ^ ones * '\\';
        /* The lowest bit set is the first such byte's: a borrow only reaches the bytes after it. */
        uint64_t found = (((x - ones * 0x20) & ~x) | ((quote - ones) & ~quote) | ((slash - ones) & ~slash)) & high;
        if (found) return k + (size_t)__builtin_ctzll(found) / 8;
    }
    for (; k < n; k++)
        if ((unsigned char)s[k] < 0x20 || s[k] == '"' || s[k] == '\\') break;
    return k;
}

/* serde_json's string: `"` and `\` escaped, control characters as \b \f \n \r \t or \u00XX. */
static void jstring(JW *w, const char *s, size_t n) {
    add(w, "\"", 1);
    for (;;) {
        size_t k = plain_bytes(s, n);
        add(w, s, k);
        if (k == n) break;
        unsigned char c = (unsigned char)s[k];
        static const char hex[] = "0123456789abcdef";
        const char *at = strchr("\"\"\\\\\bb\ff\nn\rr\tt", c);
        if (c && at) add(w, (char[]){'\\', at[1]}, 2);
        else add(w, (char[]){'\\', 'u', '0', '0', hex[c >> 4], hex[c & 15]}, 6);
        s += k + 1;
        n -= k + 1;
    }
    add(w, "\"", 1);
}

/* A float as serde_json writes it: the shortest digits (a tie to even), plain from 1e-5 up to
 * 1e16, else as 1.5e+16 or 1e-7. */
static void jfloat(JW *w, double x) {
    if (w->big) return;
    Buf *b = &w->b;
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
    int n = v2_shortest(x, d, &e, 1);
    int k = e - 1; /* x = d.ddd * 10^k */
    if (k >= -5 && k <= 15) {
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
    } else {
        v2_buf_add(b, d, 1);
        if (n > 1) {
            v2_buf_add(b, ".", 1);
            v2_buf_add(b, d + 1, (size_t)(n - 1));
        }
        v2_buf_fmt(b, "e%c%d", k < 0 ? '-' : '+', k < 0 ? -k : k);
    }
}

static const char *const NOT_JSON_HINT[] = {
    [T_FLOAT] = "JSON has no NaN or infinity: store null instead (x != x is true for NaN), or write it with Python's json "
                "in a block, as in @py(v) { __import__(\"json\").dumps(v) }",
    [T_BYTES] = "JSON holds text, not bytes: store b.hex(), or b.decode() for UTF-8 text, or base64 from a block, as in "
                "@py(b) { __import__(\"base64\").b64encode(b).decode() }",
    [T_FUNC] = "a function isn't data: store what it returns, or leave it out",
    [T_ERROR] = "an error isn't data: store its fields, as in {type: e.type, message: e.message}",
};

/* `[2]["name"]` to the value at hand. */
static void path_to(JW *w, Buf *b) {
    v2_buf_str(b, w->depth ? " at " : "");
    for (int k = 0; k < w->depth; k++) {
        if (!w->open[k].key) {
            v2_buf_fmt(b, "[%zu]", w->open[k].i);
            continue;
        }
        v2_buf_str(b, "[");
        v2_quoted(b, w->open[k].key->p, w->open[k].key->len);
        v2_buf_str(b, "]");
    }
}

static int not_json(JW *w, V v) {
    Buf path = {0};
    path_to(w, &path);
    /* A handle: to_data first, or the block for a type that can't convert (11.5). */
    if (V2_HANDLE(v)) {
        Str *plain = ((Foreign *)v.o)->plain;
        const char *how = V2_NATIVE_PTR(v) ? V2_NATIVE_OPS "; a native pointer isn't data" : plain ? plain->p : "use to_data(h) first";
        int r = v2_fail("TypeError", "cannot convert handle to JSON%s (%s)", path.p, how);
        free(path.p);
        return r;
    }
    Buf what = {0};
    if (v.t == T_FLOAT) {
        v2_buf_str(&what, "the float ");
        v2_float_text(&what, v.f);
    } else
        v2_buf_str(&what, v2_type_name(v));
    int r = v2_fail_hint("TypeError", NOT_JSON_HINT[v.t == T_FOREIGN ? T_FUNC : v.t], "cannot convert %s to JSON%s", what.p, path.p);
    free(what.p);
    free(path.p);
    return r;
}

/* A container about to be written: a cycle or nesting past 1,000 levels is a ValueError. */
static int enter(JW *w, Obj *o, const char *kind) {
    for (int k = 0; k < w->depth; k++)
        if (w->open[k].o == o) return v2_fail("ValueError", "cannot convert a cyclic %s to JSON", kind);
    if (w->depth >= MAX_JSON_DEPTH)
        return v2_fail("ValueError", "cannot convert to JSON: nested deeper than %d levels", MAX_JSON_DEPTH);
    w->open[w->depth].o = o;
    w->open[w->depth++].key = NULL;
    return 0;
}

static int write_value(JW *w, V v, size_t level) {
    switch (v.t) {
    case T_NULL: add(w, "null", 4); return 0;
    case T_BOOL: v.i ? add(w, "true", 4) : add(w, "false", 5); return 0;
    case T_INT:
        if (!w->big) w->b.len += v2_int_text(room(w, 24), v.i);
        return 0;
    case T_FLOAT:
        if (!isfinite(v.f)) return not_json(w, v);
        jfloat(w, v.f);
        return 0;
    case T_STR: {
        Str *s = (Str *)v.o;
        jstring(w, s->p, s->len);
        return 0;
    }
    case T_LIST: {
        List *l = (List *)v.o;
        if (enter(w, v.o, "list")) return 1;
        int pretty = w->indent != SIZE_MAX, at = w->depth - 1;
        add(w, "[", 1);
        for (size_t i = 0; i < l->len; i++) {
            if (i) add(w, ",", 1);
            if (pretty) pad(w, level + 1);
            w->open[at].i = i;
            if (write_value(w, l->items[i], level + 1)) return 1;
        }
        if (pretty && l->len) pad(w, level);
        add(w, "]", 1);
        w->depth--;
        return 0;
    }
    case T_DICT: {
        Dict *d = (Dict *)v.o;
        if (enter(w, v.o, "dict")) return 1;
        int pretty = w->indent != SIZE_MAX, at = w->depth - 1;
        add(w, "{", 1);
        size_t k = 0;
        for (size_t i = 0; i < d->used; i++) {
            Str *key = d->e[i].k;
            if (!key) continue;
            if (k++) add(w, ",", 1);
            if (pretty) pad(w, level + 1);
            jstring(w, key->p, key->len);
            add(w, pretty ? ": " : ":", pretty ? 2 : 1);
            w->open[at].key = key;
            if (write_value(w, d->e[i].v, level + 1)) return 1;
        }
        if (pretty && k) pad(w, level);
        add(w, "}", 1);
        w->depth--;
        return 0;
    }
    default: return not_json(w, v);
    }
}

/* to_json(value, indent = null) (5.10): compact, or pretty with `indent` spaces. */
int v2b_to_json(V *a, int site, V *out) {
    (void)site;
    size_t indent = SIZE_MAX;
    if (a[1].t == T_INT) {
        if (a[1].i < 0)
            return v2_fail("ValueError", "to_json() argument 'indent' must be >= 0, got %lld", (long long)a[1].i);
        indent = (size_t)a[1].i;
    } else if (a[1].t != T_NULL)
        return v2_fail("TypeError", "to_json() argument 'indent' must be an int or null, got %s", v2_type_name(a[1]));
    JW *w = v2_alloc(sizeof *w);
    w->b = (Buf){0};
    w->indent = indent;
    w->big = w->depth = 0;
    int r = write_value(w, a[0], 0);
    if (!r && w->big) r = v2_fail("ValueError", "to_json() result too large");
    if (r) {
        free(w->b.p);
        free(w);
        return 1;
    }
    v2_put(out, v2_str(v2_buf_take(&w->b)));
    free(w);
    return 0;
}
