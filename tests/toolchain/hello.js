// In-guest Node.js gate: modern JS, JSON, Map, Array methods, BigInt time.
const t0 = process.hrtime.bigint();
const values = Array.from({ length: 1000 }, (_, i) => i * i);
const total = values.reduce((a, b) => a + b, 0);
const m = new Map([["alpha", 1], ["beta", 2], ["gamma", 3]]);
const encoded = JSON.stringify({
  name: "ferrum",
  n: values.length,
  sum: total,
  map: [...m.keys()],
});
console.log("NODE", process.version, encoded);
console.log("NODE-OK", total === 332833500 && m.get("beta") === 2);
const ms = Number(process.hrtime.bigint() - t0) / 1e6;
console.log("NODE-TIME", ms.toFixed(3));
process.exit(total === 332833500 && m.get("beta") === 2 ? 0 : 1);
