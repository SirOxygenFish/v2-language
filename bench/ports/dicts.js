const n = 300000;
const words = ["apple", "pear", "fig", "plum", "kiwi", "lime", "date"];
const counts = new Map();
for (let i = 0; i < n; i++) { const w = words[i % words.length]; counts.set(w, (counts.get(w) ?? 0) + 1); }
const d = new Map();
for (let i = 0; i < n; i++) d.set(String(i % 5000), i);
let total = 0;
for (const [k, v] of d) total += v;
console.log(counts.get("fig"), d.size, total);
