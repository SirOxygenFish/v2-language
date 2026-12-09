const n = 30000;
const records = [];
for (let i = 0; i < n; i++) records.push({ id: i, name: `user${i}`, score: i % 97 * 1.5, tags: ["a", "b", String(i % 10)], active: i % 3 === 0 });
const text = JSON.stringify(records);
const back = JSON.parse(text);
let total = 0, active = 0;
for (const r of back) { total += r.score; if (r.active) active += 1; }
console.log(text.length, back.length, total, active, back[n - 1].name);
