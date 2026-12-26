/* Unicode: case mappings as Rust's str::to_lowercase/to_uppercase, and canonical decomposition
 * (NFD) for did-you-mean's accents (INTERNALS 5.9, 5.11). The tables are generated from Rust's
 * own data (src/build/unicode.rs). */
#include "v2rt.h"

#include <stdlib.h>

/* n characters, step apart, from lo on: the other case of each is one character, `by` away. */
typedef struct CaseRun {
    uint32_t lo;
    uint16_t n, step;
    int32_t by;
} CaseRun;

/* One whose other case is several. */
typedef struct CaseRow {
    uint32_t cp;
    uint32_t to[3];
} CaseRow;

typedef struct DecompRow {
    uint32_t cp;
    uint16_t at, n;
} DecompRow;

typedef struct ComposeRow {
    uint32_t a, b, c;
} ComposeRow;

typedef struct CccRow {
    uint32_t lo, hi;
    uint8_t k;
} CccRow;

typedef struct RangeRow {
    uint32_t lo, hi;
} RangeRow;

#include "unicode_tables.h"

#define LEN(a) (sizeof(a) / sizeof((a)[0]))

void v2_utf8_put(Buf *b, uint32_t c) {
    char t[4];
    size_t n;
    if (c < 0x80) { t[0] = (char)c; n = 1; }
    else if (c < 0x800) { t[0] = (char)(0xC0 | (c >> 6)); t[1] = (char)(0x80 | (c & 0x3F)); n = 2; }
    else if (c < 0x10000) { t[0] = (char)(0xE0 | (c >> 12)); t[1] = (char)(0x80 | ((c >> 6) & 0x3F)); t[2] = (char)(0x80 | (c & 0x3F)); n = 3; }
    else { t[0] = (char)(0xF0 | (c >> 18)); t[1] = (char)(0x80 | ((c >> 12) & 0x3F)); t[2] = (char)(0x80 | ((c >> 6) & 0x3F)); t[3] = (char)(0x80 | (c & 0x3F)); n = 4; }
    v2_buf_add(b, t, n);
}

/* Unicode White_Space (methods.c's space_at reads it as bytes). */
int v2_is_space(uint32_t c) {
    return (c >= 9 && c <= 13) || c == 0x20 || c == 0x85 || c == 0xA0 || c == 0x1680 || (c >= 0x2000 && c <= 0x200A) ||
           c == 0x2028 || c == 0x2029 || c == 0x202F || c == 0x205F || c == 0x3000;
}

/* What WSL writes for a character that a Windows file name can't hold: U+F03A for `:` (5.10). */
int v2_is_stand_in(uint32_t c) {
    return (c >= 0xF001 && c <= 0xF01F) || c == 0xF022 || c == 0xF02A || c == 0xF03A || c == 0xF03C || c == 0xF03E ||
           c == 0xF03F || c == 0xF05C || c == 0xF07C;
}

/* The row of a table for a character, a range that has it, or a pair of characters; or NULL. */
static int by_cp(const void *key, const void *row) {
    uint32_t c = *(const uint32_t *)key, r = *(const uint32_t *)row;
    return c < r ? -1 : c > r;
}
static int by_range(const void *key, const void *row) {
    uint32_t c = *(const uint32_t *)key;
    const uint32_t *r = row;
    return c < r[0] ? -1 : c > r[1];
}
static int by_run(const void *key, const void *row) {
    uint32_t c = *(const uint32_t *)key;
    const CaseRun *r = row;
    return c < r->lo ? -1 : c > r->lo + (r->n - 1u) * r->step;
}
static int by_pair(const void *key, const void *row) {
    int first = by_cp(key, row);
    return first ? first : by_cp((const uint32_t *)key + 1, (const uint32_t *)row + 1);
}
#define FIND(t, by, ...) bsearch(((uint32_t[]){__VA_ARGS__}), t, LEN(t), sizeof *(t), by)

/* Unicode's Cased and Case_Ignorable, as Rust's final sigma reads them. */
static int cased(uint32_t c) { return FIND(CASED, by_range, c) != NULL; }
static int ignorable(uint32_t c) { return FIND(IGNORABLE, by_range, c) != NULL; }

/* The code point that ends just before byte i of s. */
static uint32_t prev_cp(const char *s, size_t *i) {
    size_t j = *i;
    do j--;
    while (j > 0 && ((unsigned char)s[j] & 0xC0) == 0x80);
    size_t k = j;
    uint32_t c = v2_utf8_next(s, *i, &k);
    *i = j;
    return c;
}

/* Σ at byte at (2 bytes) is final: after a cased letter, case-ignorable ones skipped, and
 * before none. */
static int final_sigma(const char *s, size_t n, size_t at) {
    size_t i = at;
    int before = 0;
    while (i > 0) {
        uint32_t c = prev_cp(s, &i);
        if (ignorable(c)) continue;
        before = cased(c);
        break;
    }
    if (!before) return 0;
    i = at + 2;
    while (i < n) {
        uint32_t c = v2_utf8_next(s, n, &i);
        if (ignorable(c)) continue;
        return !cased(c);
    }
    return 1;
}

/* str.lower() / str.upper(): Rust's full mappings, a final capital sigma as ς (5.11). */
void v2_case(const char *s, size_t n, int upper, Buf *out) {
    size_t i = 0;
    while (i < n) {
        size_t at = i;
        uint32_t c = v2_utf8_next(s, n, &i);
        if (c < 0x80) {
            char ch = (char)c;
            if (upper && ch >= 'a' && ch <= 'z') ch = (char)(ch - 32);
            if (!upper && ch >= 'A' && ch <= 'Z') ch = (char)(ch + 32);
            v2_buf_add(out, &ch, 1);
            continue;
        }
        if (!upper && c == 0x3A3) {
            v2_utf8_put(out, final_sigma(s, n, at) ? 0x3C2 : 0x3C3);
            continue;
        }
        const CaseRun *r = upper ? FIND(UPPER, by_run, c) : FIND(LOWER, by_run, c);
        if (r && (c - r->lo) % r->step == 0) {
            v2_utf8_put(out, c + (uint32_t)r->by);
            continue;
        }
        const CaseRow *m = upper ? FIND(UPPER_MORE, by_cp, c) : FIND(LOWER_MORE, by_cp, c);
        if (!m) v2_buf_add(out, s + at, i - at);
        else
            for (int k = 0; k < 3 && m->to[k]; k++) v2_utf8_put(out, m->to[k]);
    }
}

static int ccc(uint32_t c) {
    const CccRow *r = FIND(CCC, by_range, c);
    return r ? r->k : 0;
}

typedef struct Cps {
    uint32_t *p;
    size_t n, cap;
} Cps;

static void cps_add(Cps *c, uint32_t x) {
    if (c->n == c->cap) {
        c->cap = c->cap ? c->cap * 2 : 32;
        c->p = v2_realloc(c->p, c->cap * sizeof(uint32_t));
    }
    c->p[c->n++] = x;
}

static void decompose(uint32_t c, Cps *out) {
    if (c >= 0xAC00 && c <= 0xD7A3) {
        uint32_t s = c - 0xAC00, l = 0x1100 + s / 588, v = 0x1161 + (s % 588) / 28, t = 0x11A7 + s % 28;
        cps_add(out, l);
        cps_add(out, v);
        if (t != 0x11A7) cps_add(out, t);
        return;
    }
    const DecompRow *r = FIND(DECOMP, by_cp, c);
    if (!r) cps_add(out, c);
    for (uint32_t k = 0; r && k < r->n; k++) cps_add(out, DECOMP_CHARS[r->at + k]);
}

/* The NFD form of s as code points, combining marks in canonical order; *n set. */
uint32_t *v2_nfd(const char *s, size_t len, size_t *n) {
    Cps out = {0};
    size_t i = 0;
    while (i < len) decompose(v2_utf8_next(s, len, &i), &out);
    /* canonical ordering: a stable sort of each run of non-starters by class */
    for (size_t k = 1; k < out.n; k++) {
        uint32_t c = out.p[k];
        int kc = ccc(c);
        if (!kc) continue;
        size_t j = k;
        while (j > 0 && ccc(out.p[j - 1]) > kc) {
            out.p[j] = out.p[j - 1];
            j--;
        }
        out.p[j] = c;
    }
    if (!out.p) out.p = v2_alloc(sizeof(uint32_t));
    *n = out.n;
    return out.p;
}

static uint32_t compose(uint32_t a, uint32_t b) {
    /* Hangul: L + V, and LV + T. */
    if (a >= 0x1100 && a < 0x1113 && b >= 0x1161 && b < 0x1176) return 0xAC00 + ((a - 0x1100) * 21 + (b - 0x1161)) * 28;
    if (a >= 0xAC00 && a <= 0xD7A3 && (a - 0xAC00) % 28 == 0 && b > 0x11A7 && b < 0x11C3) return a + (b - 0x11A7);
    const ComposeRow *r = FIND(COMPOSE, by_pair, a, b);
    return r ? r->c : 0;
}

/* The NFC form of s as code points (Unicode's canonical composition of the NFD form); *n set. */
uint32_t *v2_nfc(const char *s, size_t len, size_t *n) {
    size_t m;
    uint32_t *p = v2_nfd(s, len, &m);
    if (!m) {
        *n = 0;
        return p;
    }
    size_t starter = 0, out = 1;
    int starter_ok = ccc(p[0]) == 0, last = starter_ok ? 0 : 256;
    for (size_t k = 1; k < m; k++) {
        uint32_t c = p[k];
        int kc = ccc(c);
        uint32_t joined = starter_ok && (last < kc || (last == 0 && out == starter + 1)) ? compose(p[starter], c) : 0;
        if (joined) {
            p[starter] = joined;
            continue;
        }
        if (kc == 0) {
            starter = out;
            starter_ok = 1;
        }
        last = kc;
        p[out++] = c;
    }
    *n = out;
    return p;
}

/* char::is_alphanumeric. */
int v2_alnum(uint32_t c) {
    if (c < 0x80) return (c >= '0' && c <= '9') || ((c | 32) >= 'a' && (c | 32) <= 'z');
    return FIND(ALNUM, by_range, c) != NULL;
}

/* char::is_numeric. */
int v2_numeric(uint32_t c) {
    if (c < 0x80) return c >= '0' && c <= '9';
    return FIND(NUMERIC, by_range, c) != NULL;
}
