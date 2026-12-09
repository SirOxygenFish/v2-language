function count(limit) { let c = 0; for (let n = 2; n < limit; n++) { let p = 1, d = 2; while (d * d <= n) { if (n % d === 0) { p = 0; break; } d++; } c += p; } return c; }
console.log(count(100000));
