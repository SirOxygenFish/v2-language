function add(a, b) { return a + b; }
function scale(x, by = 2, plus = 0) { return x * by + plus; }
let s = 0;
for (let i = 0; i < 1000000; i++) { s = add(s, i % 7); s = s + scale(i % 5, 2, 1); }
console.log(s);
