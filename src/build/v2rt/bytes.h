/* Numbers and text as bytes: what goes between a copy of the program and the program
 * (parallel.c), and between a program and the runtime that carries it (host.c). */
#ifndef V2_BYTES_H
#define V2_BYTES_H

#include "v2rt.h"

static inline void put_u8(Buf *b, int x) {
    char c = (char)x;
    v2_buf_add(b, &c, 1);
}
static inline void put_u32(Buf *b, uint32_t x) { v2_buf_add(b, (const char *)&x, 4); }
static inline void put_u64(Buf *b, uint64_t x) { v2_buf_add(b, (const char *)&x, 8); }
static inline void put_text(Buf *b, const char *p, size_t n) {
    put_u64(b, n);
    if (n) v2_buf_add(b, p, n);
}
static inline void put_str(Buf *b, const Str *s) { put_text(b, s->p, s->len); }
static inline void put_opt(Buf *b, const Str *s) {
    put_u8(b, s != NULL);
    if (s) put_str(b, s);
}

/* Each reads at *p and moves it on. */
static inline int get_u8(const uint8_t **p) { return *(*p)++; }
static inline uint32_t get_u32(const uint8_t **p) {
    uint32_t x;
    memcpy(&x, *p, 4);
    *p += 4;
    return x;
}
static inline uint64_t get_u64(const uint8_t **p) {
    uint64_t x;
    memcpy(&x, *p, 8);
    *p += 8;
    return x;
}
static inline Str *get_str(const uint8_t **p) {
    size_t n = (size_t)get_u64(p);
    Str *s = v2_str_new((const char *)*p, n);
    *p += n;
    return s;
}
static inline Str *get_opt(const uint8_t **p) { return get_u8(p) ? get_str(p) : NULL; }

#endif
