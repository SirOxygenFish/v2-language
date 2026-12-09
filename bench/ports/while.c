#include <stdio.h>
#include <stdlib.h>
int main(int c, char **v) { long n = c > 1 ? atol(v[1]) : 10000000, s = 0, i = 0; while (i < n) { if (__builtin_add_overflow(s, i, &s)) return 1; i += 1; } printf("%ld\n", s); }
