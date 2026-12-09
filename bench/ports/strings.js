const n = 200000;
const line = "alpha,beta,gamma,delta";
let out = 0, log = "";
for (let i = 0; i < n; i++) {
  const parts = line.split(",");
  const word = parts[i % 4].toUpperCase();
  const s = `${word}-${i}`;
  out += s.replaceAll("-", "+").trim().length;
  if (i % 10 === 0) log += s;
}
console.log(out, log.length);
