const n = 300000;
const vocab = ["the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "Glue", "Language", "fast", "slow", "code", "data", "line", "Word"];
// seed * 1103515245 needs 64-bit integers: split so every step stays exact in a double.
const mul = (a, b) => ((a * (b >>> 16)) % 2147483648 * 65536 + a * (b & 0xffff)) % 2147483648;
let seed = 12345;
const lines = [];
let words = [];
for (let i = 0; i < n; i++) {
  seed = (mul(seed, 1103515245) + 12345) % 2147483648;
  words.push(vocab[seed % vocab.length]);
  if (words.length === 12) { lines.push(words.join(" ") + "."); words = []; }
}
const text = lines.join("\n");
const counts = new Map();
let longest = "";
for (const line of text.split("\n")) {
  for (const w of line.replaceAll(".", "").toLowerCase().split(/\s+/).filter((x) => x)) {
    counts.set(w, (counts.get(w) ?? 0) + 1);
    if (w.length > longest.length) longest = w;
  }
}
const names = [...counts].map(([k, v]) => `${k}=${v}`).sort();
console.log(text.length, counts.size, longest, names[0], names[names.length - 1]);
