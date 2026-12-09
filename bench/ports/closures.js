const n = 200000;
function make(i) { const k = i; const ops = { add: (a) => a + k }; return ops.add(1); }
function twice(xs) { return xs.map((x) => x * 2); }
let s = 0;
for (let i = 0; i < n; i++) s = s + make(i) + twice([i, 1])[0];
function counter() { let c = 0; return () => { c = c + 1; return c; }; }
for (let i = 0; i < Math.trunc(n / 2); i++) { const c = counter(); c(); }
console.log(s);
