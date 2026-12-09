const n = 3000000;
function check(i) { if (i % 100 === 0) throw new Error(`bad ${i}`); return i; }
let ok = 0, bad = 0;
for (let i = 0; i < n; i++) { try { ok += check(i); } catch (e) { bad += 1; } }
console.log(ok, bad);
