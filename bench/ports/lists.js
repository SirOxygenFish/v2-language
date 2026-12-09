const n = 300000;
const xs = [];
for (let i = 0; i < n; i++) xs.push(i * 37 % 1000);
let total = 0;
for (const x of xs) total += x;
for (let i = 0; i < xs.length; i++) total += xs[i];
const ys = xs.map((x) => x + 1).filter((x) => x % 2 === 0);
xs.sort((a, b) => a - b);
console.log(total, ys.length, xs[0], xs[xs.length - 1]);
