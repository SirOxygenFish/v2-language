#include <stdio.h>
#include <stdlib.h>
int main(int c, char **v) { long n = c > 1 ? atol(v[1]) : 5000000; double x = 0, y = 1.5; for (long i = 0; i < n; i++) { x = x + y * 0.5; if (x > 1000.0) x -= 1000.0; } printf("%.17g\n", x); }
