/* The hints of int() and float() for text they can't read (DOCS 5.10): what makes the text a
 * number they read, as src/runtime/builtins.rs `number_hint` says it. */
#include "v2rt.h"

#include <stdio.h>

int v2_numeric(uint32_t c);

/* -- text helpers ------------------------------------------------------------------------------- */

typedef struct T {
    const char *p;
    size_t n;
} T;

static int number(T t) {
    double d;
    return v2_parse_f64(t.p, t.n, &d);
}

/* str::parse::<i64>. */
static int parses_i64(T t) {
    size_t i = t.n && (t.p[0] == '+' || t.p[0] == '-');
    if (i >= t.n) return 0;
    uint64_t lim = t.p[0] == '-' ? (uint64_t)INT64_MAX + 1 : (uint64_t)INT64_MAX, v = 0;
    for (size_t k = i; k < t.n; k++) {
        if (t.p[k] < '0' || t.p[k] > '9') return 0;
        unsigned d = (unsigned)(t.p[k] - '0');
        if (v > (lim - d) / 10) return 0;
        v = v * 10 + d;
    }
    return 1;
}

static int has_cp(T t, uint32_t c) {
    for (size_t i = 0; i < t.n;)
        if (v2_utf8_next(t.p, t.n, &i) == c) return 1;
    return 0;
}

/* The next part of t between white space, from *i on; one of no bytes at the end. */
static T next_part(T t, size_t *i) {
    size_t from = *i, to = *i;
    while (to < t.n) {
        size_t k = to;
        int space = v2_is_space(v2_utf8_next(t.p, t.n, &k));
        if (space && to > from) break;
        to = k;
        if (space) from = to;
    }
    *i = to;
    return (T){t.p + from, to - from};
}

/* t with each `from` (a code point) as `to` (text): into b, which is cleared first. */
static T replaced(Buf *b, T t, uint32_t from, const char *to) {
    b->len = 0;
    v2_buf_add(b, "", 0);
    for (size_t i = 0; i < t.n;) {
        size_t at = i;
        uint32_t c = v2_utf8_next(t.p, t.n, &i);
        if (c == from) v2_buf_str(b, to);
        else v2_buf_add(b, t.p + at, i - at);
    }
    return (T){b->p, b->len};
}

static int is_space(uint32_t c) { return c == ' ' || c == 0xA0 || c == 0x202F || c == 0x2009; }

/* A character as a V2 string writes it in a hint: an invisible space as its escape. */
static void char_text(Buf *b, uint32_t c) {
    if (c == 0xA0 || c == 0x202F || c == 0x2009) v2_buf_fmt(b, "\\u{%x}", c);
    else v2_utf8_put(b, c);
}

/* Whether c is the zero of its script's digits: numeric, after numeric ones in tens or none. */
static int zero_digit(uint32_t c) {
    if (!v2_numeric(c)) return 0;
    uint32_t before = 0;
    for (uint32_t n = 1; n <= c; n++) {
        uint32_t p = c - n;
        if ((p >= 0xD800 && p <= 0xDFFF) || !v2_numeric(p)) break;
        before++;
    }
    return before % 10 == 0;
}

/* -- the cases ---------------------------------------------------------------------------------- */

static T no_sign(T t) { return t.n && (t.p[0] == '+' || t.p[0] == '-') ? (T){t.p + 1, t.n - 1} : t; }

/* `1 234,5`, `1’234.5`, `1,234.56`: digits in groups of three with one separator between them. */
static int grouped_hint(T t, int is_int, Buf *h) {
    T body = no_sign(t);
    size_t first = 0;
    while (first < body.n && body.p[first] >= '0' && body.p[first] <= '9') first++;
    if (first >= body.n) return 0;
    size_t i = first;
    uint32_t sep = v2_utf8_next(body.p, body.n, &i);
    size_t sl = i - first;
    if (first < 1 || first > 3 || body.p[0] == '0' ||
        !(sep == ' ' || sep == 0xA0 || sep == 0x202F || sep == 0x2009 || sep == '\'' || sep == 0x2019 || sep == ',' || sep == '.'))
        return 0;
    size_t r = first;
    int groups = 0;
    while (r + sl <= body.n && !memcmp(body.p + r, body.p + first, sl)) {
        size_t g = r + sl;
        if (body.n - g < 3) return 0;
        for (size_t k = 0; k < 3; k++)
            if (body.p[g + k] < '0' || body.p[g + k] > '9') return 0;
        if (g + 3 < body.n && body.p[g + 3] >= '0' && body.p[g + 3] <= '9') return 0;
        r = g + 3;
        groups++;
    }
    char decimal = 0;
    if (r < body.n) {
        char d = body.p[r];
        if ((d == '.' || d == ',') && (uint32_t)(unsigned char)d != sep && body.n - r > 1) {
            for (size_t k = r + 1; k < body.n; k++)
                if (body.p[k] < '0' || body.p[k] > '9') return 0;
            decimal = d;
        } else
            return 0;
    }
    if (groups == 1 && !decimal && (sep == '.' || sep == ',')) return 0;
    const char *name = sep == 0xA0 ? "no-break spaces (U+00A0)" : sep == 0x202F ? "narrow no-break spaces (U+202F)"
                     : sep == 0x2009 ? "thin spaces (U+2009)" : sep == '\'' ? "apostrophes" : sep == 0x2019 ? "apostrophes (U+2019)"
                     : sep == ',' ? "commas" : "points";
    const char *f = is_int && !decimal ? "int" : "float", *swap = decimal == ',' ? ".replace(\",\", \".\")" : "";
    if (sep == ' ') { /* `640 480`: one number, or two */
        v2_buf_fmt(h, "if the spaces are between thousands, %s(x.replace(\" \", \"\")%s) reads it; if they are between numbers, x%s.split().map(%s) reads each", f, swap, swap, f);
        return 1;
    }
    if (sep == ',' && !decimal) { /* `100,200,300` */
        v2_buf_fmt(h, "if the commas are between thousands, %s(x.replace(\",\", \"\")) reads it; if they are between numbers, x.split(\",\").map(%s) reads each", f, f);
        return 1;
    }
    if (sep == '.' && !decimal) { /* `192.168.100.200` */
        v2_buf_fmt(h, "if the points are between thousands, %s(x.replace(\".\", \"\")) reads it", f);
        return 1;
    }
    v2_buf_fmt(h, "the text has %s between thousands%s: %s(x.replace(\"", name, decimal == ',' ? " and a decimal comma" : "", f);
    char_text(h, sep);
    v2_buf_fmt(h, "\", \"\")%s)", swap);
    return 1;
}

/* `1.234`, `-1,234`: one point or comma before exactly three digits; the mark and the text
 * without it. */
static int thousands(T t, char *mark, Buf *whole) {
    T body = no_sign(t);
    size_t at = 0;
    while (at < body.n && body.p[at] != '.' && body.p[at] != ',') at++;
    if (at == body.n) return 0;
    if (at < 1 || at > 3 || body.p[0] == '0' || body.n - at - 1 != 3) return 0;
    for (size_t k = 0; k < body.n; k++)
        if (k != at && (body.p[k] < '0' || body.p[k] > '9')) return 0;
    *mark = body.p[at];
    /* t.replacen(mark, "", 1) */
    const char *m = memchr(t.p, *mark, t.n);
    v2_buf_add(whole, t.p, (size_t)(m - t.p));
    v2_buf_add(whole, m + 1, t.n - (size_t)(m - t.p) - 1);
    return 1;
}

/* U+066C (the Arabic thousands separator) out and U+066B (its decimal one) a point, and the
 * replaces a hint writes for that. */
static T arabic_marks(T t, Buf *plain, Buf *replaces) {
    if (has_cp(t, 0x66C)) v2_buf_str(replaces, ".replace(\"\xD9\xAC\", \"\")");
    if (has_cp(t, 0x66B)) v2_buf_str(replaces, ".replace(\"\xD9\xAB\", \".\")");
    Buf tmp = {0};
    T a = replaced(&tmp, t, 0x66C, "");
    T b = replaced(plain, a, 0x66B, ".");
    free(tmp.p);
    return b;
}

/* The characters of t when each is numeric, else 0. */
static size_t numerals(T t) {
    size_t k = 0;
    for (size_t i = 0; i < t.n; k++)
        if (!v2_numeric(v2_utf8_next(t.p, t.n, &i))) return 0;
    return k;
}

/* Whether the marks `mark` in t, in digits of another script, can be between thousands. */
static int between_thousands(T t, char mark) {
    /* (whole, part): split at the first `,` `.` or U+066B that isn't `mark` */
    size_t cut = t.n, after = t.n;
    for (size_t i = 0; i < t.n;) {
        size_t at = i;
        uint32_t c = v2_utf8_next(t.p, t.n, &i);
        if (c != (uint32_t)(unsigned char)mark && (c == ',' || c == '.' || c == 0x66B)) {
            cut = at;
            after = i;
            break;
        }
    }
    T whole = {t.p, cut}, part = {t.p + after, t.n - after};
    if (memchr(part.p, mark, part.n)) return 0;
    /* groups of `whole` split at mark */
    size_t start = 0, groups = 0, last = 0;
    for (size_t i = 0; i <= whole.n; i++) {
        if (i < whole.n && whole.p[i] != mark) continue;
        T g = {whole.p + start, i - start};
        if (!groups++) {
            /* the first group, after a sign and bidi marks */
            for (size_t k = 0; k < g.n; k = 0) {
                uint32_t c = v2_utf8_next(g.p, g.n, &k);
                if (!(c == '+' || c == '-' || c == 0x61C || c == 0x200E || c == 0x200F)) break;
                g = (T){g.p + k, g.n - k};
            }
            size_t q = 0;
            last = numerals(g);
            if (last < 1 || last > 3 || zero_digit(v2_utf8_next(g.p, g.n, &q))) return 0;
        } else {
            last = numerals(g);
            if (last < 2 || last > 3) return 0;
        }
        start = i + 1;
    }
    return groups > 1 && last == 3;
}

/* The replaces that make t, in digits of another script, text Python's float() reads. */
static void other_digits(T t, Buf *r) {
    static const uint32_t marks[] = {0x61C, 0x200E, 0x200F};
    for (int k = 0; k < 3; k++)
        if (has_cp(t, marks[k])) v2_buf_fmt(r, ".replace(\"\\u%04x\", \"\")", marks[k]);
    if (between_thousands(t, ',')) v2_buf_str(r, ".replace(\",\", \"\")");
    Buf plain = {0};
    arabic_marks(t, &plain, r);
    free(plain.p);
}

static int number_hint(T t, int is_int, Buf *h);

static void minus_hint(T t, int is_int, Buf *h) {
    const char *f = is_int ? "int" : "float";
    Buf pb = {0};
    T plain = replaced(&pb, t, 0x2212, "-");
    const char *head = "the text has a minus sign U+2212, as Intl writes it";
    int reads = is_int ? parses_i64(plain) : number(plain);
    if (reads) v2_buf_fmt(h, "%s: %s(x.replace(\"\xE2\x88\x92\", \"-\"))", head, f);
    else {
        Buf then = {0};
        if (number_hint(plain, is_int, &then)) {
            v2_buf_fmt(h, "%s: x = x.replace(\"\xE2\x88\x92\", \"-\") changes it; then ", head);
            v2_buf_add(h, then.p, then.len);
        } else
            v2_buf_fmt(h, "%s: x.replace(\"\xE2\x88\x92\", \"-\") changes it", head);
        free(then.p);
    }
    free(pb.p);
}

static int number_hint(T t, int is_int, Buf *h) {
    const char *f = is_int ? "int" : "float";
    size_t ln = 0;
    while (ln < t.n && ((t.p[ln] >= '0' && t.p[ln] <= '9') || t.p[ln] == '-' || t.p[ln] == '+' || t.p[ln] == '.' || t.p[ln] == ',')) ln++;
    T lead = {t.p, ln};
    Buf tmp = {0}, tmp2 = {0};
    int r = 1;
    if (!t.n) v2_buf_str(h, "the text is empty: an empty line from input() is \"\"");
    else if (t.n >= 2 && t.p[0] == '0' && (t.p[1] == 'x' || t.p[1] == 'X'))
        v2_buf_fmt(h, "%s() reads decimal digits: for hex text, convert it in a block, as in @py(x) { int(x, 16) }", f);
    else if (has_cp(t, 0x2212)) minus_hint(t, is_int, h);
    else if (memchr(t.p, '_', t.n) && number(replaced(&tmp, t, '_', "")))
        v2_buf_fmt(h, "%s() reads digits without _: %s(x.replace(\"_\", \"\"))", f, !is_int || parses_i64((T){tmp.p, tmp.len}) ? f : "float");
    else if ((has_cp(t, 0x66B) || has_cp(t, 0x66C)) && number(arabic_marks(t, &tmp, &tmp2))) {
        const char *g = !is_int || parses_i64((T){tmp.p, tmp.len}) ? f : "float";
        int th = has_cp(t, 0x66C), dec = has_cp(t, 0x66B);
        const char *has = th && dec ? "U+066C and U+066B, the Arabic thousands and decimal separators"
                        : th        ? "U+066C, the Arabic thousands separator"
                                    : "U+066B, the Arabic decimal separator";
        v2_buf_fmt(h, "the text has %s: %s(x", has, g);
        v2_buf_add(h, tmp2.p, tmp2.len);
        v2_buf_str(h, ")");
    } else if (grouped_hint(t, is_int, h)) {
    } else {
        /* spaces between digits */
        static const uint32_t sp[4] = {' ', 0xA0, 0x2009, 0x202F};
        tmp.len = 0;
        v2_buf_add(&tmp, "", 0);
        for (size_t i = 0; i < t.n;) {
            size_t at = i;
            if (!is_space(v2_utf8_next(t.p, t.n, &i))) v2_buf_add(&tmp, t.p + at, i - at);
        }
        int parts = 0, numbers = 0, ints = 0, digits = 0;
        size_t next = 0;
        for (T p; (p = next_part(t, &next)).n; parts++) {
            numbers += number(p);
            ints += parses_i64(p);
            for (size_t k = 0, had = 0; k < p.n && !had; k++) digits += had = p.p[k] >= '0' && p.p[k] <= '9';
        }
        char mark;
        Buf whole = {0};
        if (parts > 1 && numbers == parts) {
            v2_buf_fmt(h, "the text has %d numbers: x.split().map(%s) reads each", parts, ints == parts ? f : "float");
        } else if (tmp.len < t.n && number((T){tmp.p, tmp.len}) && digits == 1) {
            v2_buf_fmt(h, "%s() reads a number without spaces in it: %s(x", f, parses_i64((T){tmp.p, tmp.len}) ? f : "float");
            for (int k = 0; k < 4; k++)
                if (has_cp(t, sp[k])) {
                    v2_buf_str(h, ".replace(\"");
                    char_text(h, sp[k]);
                    v2_buf_str(h, "\", \"\")");
                }
            v2_buf_str(h, ")");
        } else if (thousands(t, &mark, &whole)) {
            if (mark == '.')
                v2_buf_fmt(h, "if the point is between thousands, int(x.replace(\".\", \"\")) reads %s; if it is a decimal point, use float(x), or int(float(x)) to drop what is after the point", whole.p);
            else {
                v2_buf_fmt(h, "if the comma is between thousands, %s(x.replace(\",\", \"\")) reads %s; if it is a decimal comma, ", f, whole.p);
                T point = replaced(&tmp, t, ',', ".");
                if (is_int) v2_buf_str(h, "int(float(x.replace(\",\", \".\"))) drops what is after it");
                else v2_buf_fmt(h, "float(x.replace(\",\", \".\")) reads %.*s", (int)point.n, point.p);
            }
        } else if (lead.n && memchr(lead.p, ',', lead.n - 1) && number(replaced(&tmp, lead, ',', ".")))
            v2_buf_str(h, "write the decimal point as a point, as in 3.7: x.replace(\",\", \".\") changes it");
        else if (is_int && !parses_i64(lead) && number(lead)) {
            int all = number(t);
            v2_buf_str(h, all ? "int() reads whole numbers, as in 13: for " : "int() reads a whole number alone, without other text: float(\"");
            v2_buf_add(h, t.p, all ? t.n : lead.n);
            v2_buf_str(h, all ? ", use float(x), or int(float(x)) to drop what is after the point" : "\") would work");
        } else {
            int other = 0, later_numeric = 0, ascii_digit = 0;
            for (size_t i = 0; i < t.n;) {
                size_t at = i;
                uint32_t c = v2_utf8_next(t.p, t.n, &i);
                if (v2_numeric(c) && !(c >= '0' && c <= '9')) other = 1;
                if (at >= ln && v2_numeric(c)) later_numeric = 1;
                if (c >= '0' && c <= '9') ascii_digit = 1;
            }
            if (other) {
                const char *g = has_cp(t, 0x66B) || (memchr(t.p, '.', t.n) && !between_thousands(t, '.')) ? "float" : f;
                Buf rep = {0};
                other_digits(t, &rep);
                v2_buf_fmt(h, "%s() reads the digits 0 to 9 only: for other digits, convert in a block, as in @py(x) { %s(x", f, g);
                v2_buf_add(h, rep.p, rep.len);
                v2_buf_str(h, ") }");
                free(rep.p);
            } else if (ln && ln < t.n && number(lead) && !later_numeric) {
                v2_buf_fmt(h, "%s() reads the number alone, without other text: '", f);
                v2_buf_add(h, lead.p, lead.n);
                v2_buf_str(h, "' would work");
            } else if (!ascii_digit)
                v2_buf_str(h, "the text has no digits: a number is written with digits, as in 13");
            else
                r = 0;
        }
        free(whole.p);
    }
    free(tmp.p);
    free(tmp2.p);
    return r;
}

/* The hint for the trimmed text t of an int() (`is_int`) or float() that failed: v2_err's. */
void v2_number_hint(const char *p, size_t n, int is_int) {
    Buf h = {0};
    if (number_hint((T){p, n}, is_int, &h) && v2_err && !v2_err->hint) v2_err->hint = v2_buf_take(&h);
    else free(h.p);
}
