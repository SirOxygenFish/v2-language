#include <stdio.h>
#include <stdlib.h>
int main(int c, char **v) { long lim = c > 1 ? atol(v[1]) : 100000, cnt = 0; for (long n = 2; n < lim; n++) { long p = 1; for (long d = 2; d * d <= n; d++) if (n % d == 0) { p = 0; break; } cnt += p; } printf("%ld\n", cnt); }
